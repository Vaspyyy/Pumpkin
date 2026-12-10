use std::cell::RefCell;
use std::sync::{Arc, Mutex, RwLock, Weak};

use arc_swap::ArcSwap;
use pumpkin_data::entity::EntityType;
use pumpkin_util::math::boundingbox::BoundingBox;
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::atomic::AtomicBoundingBox;
use crate::entity::mob::has_game_event_listener;
use crate::entity::player::Player;

type Registry = Vec<Arc<dyn EntityBase>>;
type PlayerRegistry = Vec<Arc<Player>>;
type Cell = [i32; 3];

const CELL_SIZE: f64 = 4.0;
// This limits index allocation, not entity size or query coverage.
const MAX_ENTITY_CELLS: u64 = 64;

thread_local! {
    static SCRATCH_SLOTS: RefCell<Vec<usize>> = RefCell::new(Vec::with_capacity(64));
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellRange {
    min: Cell,
    max: Cell,
}

impl CellRange {
    #[inline]
    fn of(area: &BoundingBox) -> Option<Self> {
        let min = [area.min.x, area.min.y, area.min.z];
        let max = [area.max.x, area.max.y, area.max.z];
        if min
            .iter()
            .zip(max)
            .any(|(min, max)| !min.is_finite() || !max.is_finite() || *min > max)
        {
            return None;
        }
        Some(Self {
            min: min.map(|n| (n / CELL_SIZE).floor() as i32),
            max: max.map(|n| (n / CELL_SIZE).floor() as i32),
        })
    }

    #[inline]
    fn is_single_cell(self) -> bool {
        self.min == self.max
    }

    #[inline]
    fn count(self) -> u64 {
        self.min
            .into_iter()
            .zip(self.max)
            .fold(1u64, |count, (min, max)| {
                count.saturating_mul((i64::from(max) - i64::from(min) + 1) as u64)
            })
    }

    fn cells(self) -> impl Iterator<Item = Cell> {
        (self.min[0]..=self.max[0]).flat_map(move |x| {
            (self.min[1]..=self.max[1])
                .flat_map(move |y| (self.min[2]..=self.max[2]).map(move |z| [x, y, z]))
        })
    }

    #[inline]
    fn contains(self, cell: Cell) -> bool {
        (0..3).all(|axis| self.min[axis] <= cell[axis] && cell[axis] <= self.max[axis])
    }
}

#[inline]
fn swap_remove_slot(vec: &mut Vec<usize>, slot: usize) {
    if let Some(pos) = vec.iter().position(|&m| m == slot) {
        vec.swap_remove(pos);
    }
}

/// Incremental `SoA` broad-phase spatial index for non-player entities.
///
/// Supports O(1) incremental `push_one` / `remove_one` updates via dense slot
/// recycling while preserving exact registry order through monotonic `ranks`.
/// Falls back seamlessly to `rebuild` if external code (such as tests) replaces
/// `world.entities` directly.
#[derive(Default)]
struct Index {
    registry: Weak<Registry>,
    next_rank: u64,
    free_slots: Vec<usize>,
    /// Live entity handles indexed by slot (`None` when slot is free).
    entities: Vec<Option<Arc<dyn EntityBase>>>,
    ids: Vec<i32>,
    uuids_vec: Vec<Uuid>,
    /// Monotonic list-order rank for deterministic ordering across slot reuse.
    ranks: Vec<u64>,
    ranges: Vec<Option<CellRange>>,
    /// Per-instance lock-free bounds copy so exact tests skip the entity itself.
    bounds: Vec<AtomicBoundingBox>,
    types: Vec<&'static EntityType>,
    is_listener: Vec<bool>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    /// Mobs with game event listeners, kept in rank order.
    listeners: Vec<usize>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl Index {
    #[inline]
    fn matches(&self, registry: &Arc<Registry>) -> bool {
        self.registry.strong_count() > 0 && self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<Registry>) {
        self.next_rank = 0;
        self.free_slots.clear();
        self.entities.clear();
        self.ids.clear();
        self.uuids_vec.clear();
        self.ranks.clear();
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.types.clear();
        self.bounds.clear();
        self.is_listener.clear();
        self.listeners.clear();

        let len = registry.len();
        self.entities.reserve(len);
        self.ids.reserve(len);
        self.uuids_vec.reserve(len);
        self.ranks.reserve(len);
        self.ranges.reserve(len);
        self.types.reserve(len);
        self.bounds.reserve(len);
        self.is_listener.reserve(len);

        for registered in registry.iter() {
            self.insert_entry(registered.clone());
        }
        self.registry = Arc::downgrade(registry);
    }

    fn insert_entry(&mut self, registered: Arc<dyn EntityBase>) {
        let entity = registered.get_entity();
        let entity_id = entity.entity_id;
        let entity_uuid = entity.entity_uuid;
        let entity_type = entity.entity_type;
        let listener = registered.get_mob().is_some_and(has_game_event_listener);
        let bounds = entity.bounding_box.load();
        let range = Self::entity_range(&bounds);
        let rank = self.next_rank;
        self.next_rank += 1;

        let slot = if let Some(slot) = self.free_slots.pop() {
            self.entities[slot] = Some(registered);
            self.ids[slot] = entity_id;
            self.uuids_vec[slot] = entity_uuid;
            self.ranks[slot] = rank;
            self.types[slot] = entity_type;
            self.bounds[slot].store(bounds);
            self.ranges[slot] = range;
            self.is_listener[slot] = listener;
            slot
        } else {
            let slot = self.entities.len();
            self.entities.push(Some(registered));
            self.ids.push(entity_id);
            self.uuids_vec.push(entity_uuid);
            self.ranks.push(rank);
            self.types.push(entity_type);
            self.bounds.push(AtomicBoundingBox::new(bounds));
            self.ranges.push(range);
            self.is_listener.push(listener);
            slot
        };

        self.slots.insert(entity_id, slot);
        // The first in list order wins, like a linear search.
        self.uuids.entry(entity_uuid).or_insert(slot);
        if listener {
            self.listeners.push(slot);
        }
        self.insert_spatial(slot, range);
    }

    fn remove_entry(&mut self, entity_id: i32) {
        let Some(slot) = self.slots.remove(&entity_id) else {
            return;
        };
        let uuid = self.uuids_vec[slot];
        if self.uuids.get(&uuid).copied() == Some(slot) {
            self.uuids.remove(&uuid);
        }
        if self.is_listener[slot] {
            self.listeners.retain(|&s| s != slot);
            self.is_listener[slot] = false;
        }
        self.remove_spatial(slot, self.ranges[slot]);
        self.ranges[slot] = None;
        self.entities[slot] = None;
        self.free_slots.push(slot);
    }

    #[inline]
    fn entity_range(area: &BoundingBox) -> Option<CellRange> {
        CellRange::of(area).filter(|range| range.count() <= MAX_ENTITY_CELLS)
    }

    fn insert_spatial(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn remove_spatial(&mut self, slot: usize, previous: Option<CellRange>) {
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    swap_remove_slot(entry.get_mut(), slot);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            swap_remove_slot(&mut self.oversized, slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Self::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        self.remove_spatial(slot, previous);
        self.ranges[slot] = next;
        self.insert_spatial(slot, next);
    }

    #[inline]
    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    /// Fills `out` with live slots whose type passes `matches` and whose exact
    /// bounds intersect `area`, optionally sorted in registry rank order.
    fn collect_intersecting(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        need_order: bool,
        out: &mut Vec<usize>,
    ) {
        out.clear();
        let Some(range) = CellRange::of(area) else {
            for (slot, ent) in self.entities.iter().enumerate() {
                if ent.is_some() && matches(self.types[slot]) && self.intersects(slot, area) {
                    out.push(slot);
                }
            }
            if need_order && out.len() > 1 {
                out.sort_unstable_by_key(|&slot| self.ranks[slot]);
            }
            return;
        };

        // Fast path: single-cell query with no oversized entities needs no dedup.
        if range.is_single_cell() && self.oversized.is_empty() {
            if let Some(members) = self.cells.get(&range.min) {
                for &slot in members {
                    if matches(self.types[slot]) && self.intersects(slot, area) {
                        out.push(slot);
                    }
                }
            }
            if need_order && out.len() > 1 {
                out.sort_unstable_by_key(|&slot| self.ranks[slot]);
            }
            return;
        }

        for &slot in &self.oversized {
            if matches(self.types[slot]) && self.intersects(slot, area) {
                out.push(slot);
            }
        }
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    for &slot in members {
                        if matches(self.types[slot]) && self.intersects(slot, area) {
                            out.push(slot);
                        }
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    for &slot in members {
                        if matches(self.types[slot]) && self.intersects(slot, area) {
                            out.push(slot);
                        }
                    }
                }
            }
        }
        if out.len() > 1 {
            if need_order {
                out.sort_unstable_by_key(|&slot| (self.ranks[slot], slot));
            } else {
                out.sort_unstable();
            }
            out.dedup();
        }
    }
}

#[derive(Default)]
struct PlayerIndex {
    registry: Weak<PlayerRegistry>,
    next_rank: u64,
    free_slots: Vec<usize>,
    players: Vec<Option<Arc<Player>>>,
    ids: Vec<i32>,
    uuids_vec: Vec<Uuid>,
    ranks: Vec<u64>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    bounds: Vec<AtomicBoundingBox>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl PlayerIndex {
    #[inline]
    fn matches(&self, registry: &Arc<PlayerRegistry>) -> bool {
        self.registry.strong_count() > 0 && self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<PlayerRegistry>) {
        self.next_rank = 0;
        self.free_slots.clear();
        self.players.clear();
        self.ids.clear();
        self.uuids_vec.clear();
        self.ranks.clear();
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.bounds.clear();
        for player in registry.iter() {
            self.insert_entry(player.clone());
        }
        self.registry = Arc::downgrade(registry);
    }

    fn insert_entry(&mut self, player: Arc<Player>) {
        let entity = player.get_entity();
        let entity_id = entity.entity_id;
        let uuid = player.gameprofile.id;
        let bounds = entity.bounding_box.load();
        let range = Index::entity_range(&bounds);
        let rank = self.next_rank;
        self.next_rank += 1;

        let slot = if let Some(slot) = self.free_slots.pop() {
            self.players[slot] = Some(player);
            self.ids[slot] = entity_id;
            self.uuids_vec[slot] = uuid;
            self.ranks[slot] = rank;
            self.bounds[slot].store(bounds);
            self.ranges[slot] = range;
            slot
        } else {
            let slot = self.players.len();
            self.players.push(Some(player));
            self.ids.push(entity_id);
            self.uuids_vec.push(uuid);
            self.ranks.push(rank);
            self.bounds.push(AtomicBoundingBox::new(bounds));
            self.ranges.push(range);
            slot
        };

        self.slots.insert(entity_id, slot);
        self.uuids.entry(uuid).or_insert(slot);
        self.insert_spatial(slot, range);
    }

    fn remove_by_uuid(&mut self, uuid: Uuid) {
        let Some(slot) = self.uuids.remove(&uuid) else {
            return;
        };
        let entity_id = self.ids[slot];
        if self.slots.get(&entity_id).copied() == Some(slot) {
            self.slots.remove(&entity_id);
        }
        self.remove_spatial(slot, self.ranges[slot]);
        self.ranges[slot] = None;
        self.players[slot] = None;
        self.free_slots.push(slot);
    }

    fn insert_spatial(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn remove_spatial(&mut self, slot: usize, previous: Option<CellRange>) {
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    swap_remove_slot(entry.get_mut(), slot);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            swap_remove_slot(&mut self.oversized, slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Index::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        self.remove_spatial(slot, previous);
        self.ranges[slot] = next;
        self.insert_spatial(slot, next);
    }

    #[inline]
    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn collect_intersecting(&self, area: &BoundingBox, need_order: bool, out: &mut Vec<usize>) {
        out.clear();
        let Some(range) = CellRange::of(area) else {
            for (slot, player) in self.players.iter().enumerate() {
                if player.is_some() && self.intersects(slot, area) {
                    out.push(slot);
                }
            }
            if need_order && out.len() > 1 {
                out.sort_unstable_by_key(|&slot| self.ranks[slot]);
            }
            return;
        };

        if range.is_single_cell() && self.oversized.is_empty() {
            if let Some(members) = self.cells.get(&range.min) {
                for &slot in members {
                    if self.intersects(slot, area) {
                        out.push(slot);
                    }
                }
            }
            if need_order && out.len() > 1 {
                out.sort_unstable_by_key(|&slot| self.ranks[slot]);
            }
            return;
        }

        for &slot in &self.oversized {
            if self.intersects(slot, area) {
                out.push(slot);
            }
        }
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    for &slot in members {
                        if self.intersects(slot, area) {
                            out.push(slot);
                        }
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    for &slot in members {
                        if self.intersects(slot, area) {
                            out.push(slot);
                        }
                    }
                }
            }
        }
        if out.len() > 1 {
            if need_order {
                out.sort_unstable_by_key(|&slot| (self.ranks[slot], slot));
            } else {
                out.sort_unstable();
            }
            out.dedup();
        }
    }
}

/// Releases a reserved entity UUID when `World::add_entity_silent` finishes or unwinds.
pub struct PendingUuidGuard<'a> {
    pending_uuids: &'a Mutex<FxHashSet<Uuid>>,
    uuid: Uuid,
}

impl Drop for PendingUuidGuard<'_> {
    fn drop(&mut self) {
        self.pending_uuids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.uuid);
    }
}

/// Live incremental broad phase for the world's non-player and player queries.
#[derive(Default)]
pub struct EntityIndex {
    inner: RwLock<Index>,
    players: RwLock<PlayerIndex>,
    pending_uuids: Mutex<FxHashSet<Uuid>>,
}

impl EntityIndex {
    /// Atomically reserves `uuid` if neither another pending registration nor `is_taken` owns it.
    pub fn try_claim_entity_uuid(
        &self,
        uuid: Uuid,
        is_taken: impl FnOnce() -> bool,
    ) -> Option<PendingUuidGuard<'_>> {
        let mut pending = self
            .pending_uuids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.contains(&uuid) || is_taken() {
            return None;
        }
        pending.insert(uuid);
        drop(pending);
        Some(PendingUuidGuard {
            pending_uuids: &self.pending_uuids,
            uuid,
        })
    }

    /// O(1) UUID membership check against both entities and online players.
    pub fn contains_uuid(
        &self,
        entities_swap: &ArcSwap<Registry>,
        players_swap: &ArcSwap<PlayerRegistry>,
        uuid: Uuid,
    ) -> bool {
        if self.with_index(entities_swap, |index| index.uuids.contains_key(&uuid)) {
            return true;
        }
        if players_swap.load().is_empty() {
            return false;
        }
        self.with_players(players_swap, |index| index.uuids.contains_key(&uuid))
    }

    /// Incrementally adds `entity` to both `entities_swap` and the spatial index
    /// in O(1) without triggering a full index rebuild.
    pub fn insert_entity(&self, entities_swap: &ArcSwap<Registry>, entity: Arc<dyn EntityBase>) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = entities_swap.load_full();
        if !index.matches(&current) {
            index.rebuild(&current);
        }
        let mut next = Vec::with_capacity(current.len() + 1);
        next.extend(current.iter().cloned());
        next.push(entity.clone());
        let next = Arc::new(next);
        entities_swap.store(next.clone());
        index.insert_entry(entity);
        index.registry = Arc::downgrade(&next);
    }

    /// Incrementally removes `entity_id` from both `entities_swap` and the spatial
    /// index in O(1) without triggering a full index rebuild.
    pub fn remove_entity(&self, entities_swap: &ArcSwap<Registry>, entity_id: i32) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = entities_swap.load_full();
        if !index.matches(&current) {
            index.rebuild(&current);
        }
        let mut next = Vec::with_capacity(current.len());
        for ent in current.iter() {
            if ent.get_entity().entity_id != entity_id {
                next.push(ent.clone());
            }
        }
        let next = Arc::new(next);
        entities_swap.store(next.clone());
        index.remove_entry(entity_id);
        index.registry = Arc::downgrade(&next);
    }

    /// Incrementally removes all entities for which `should_remove` returns `true`
    /// and returns the removed list, without rebuilding the surviving entities.
    pub fn remove_entities_matching(
        &self,
        entities_swap: &ArcSwap<Registry>,
        should_remove: impl Fn(&Arc<dyn EntityBase>) -> bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = entities_swap.load_full();
        if !index.matches(&current) {
            index.rebuild(&current);
        }
        let mut kept = Vec::with_capacity(current.len());
        let mut removed = Vec::new();
        for ent in current.iter() {
            if should_remove(ent) {
                removed.push(ent.clone());
            } else {
                kept.push(ent.clone());
            }
        }
        if removed.is_empty() {
            return removed;
        }
        let next = Arc::new(kept);
        entities_swap.store(next.clone());
        for ent in &removed {
            index.remove_entry(ent.get_entity().entity_id);
        }
        index.registry = Arc::downgrade(&next);
        removed
    }

    /// Reorders recently-spawned entities in `entities_swap` and updates their
    /// `ranks` in place without rebuilding spatial cells.
    pub fn reorder_tick_spawns(
        &self,
        entities_swap: &ArcSwap<Registry>,
        rank_by_id: &FxHashMap<i32, usize>,
    ) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = entities_swap.load_full();
        if !index.matches(&current) {
            index.rebuild(&current);
        }
        let (mut spawned, mut kept): (Vec<_>, Vec<_>) = current
            .iter()
            .cloned()
            .partition(|entity| rank_by_id.contains_key(&entity.get_entity().entity_id));
        spawned.sort_by_key(|entity| rank_by_id[&entity.get_entity().entity_id]);
        for ent in &spawned {
            if let Some(&slot) = index.slots.get(&ent.get_entity().entity_id) {
                index.ranks[slot] = index.next_rank;
                index.next_rank += 1;
            }
        }
        if index.listeners.len() > 1 {
            let index_ref = &mut *index;
            let ranks = &index_ref.ranks;
            index_ref
                .listeners
                .sort_unstable_by_key(|&slot| ranks[slot]);
        }
        kept.append(&mut spawned);
        let next = Arc::new(kept);
        entities_swap.store(next.clone());
        index.registry = Arc::downgrade(&next);
    }

    /// Incrementally adds `player` to `players_swap` and the player spatial index.
    pub fn insert_player(&self, players_swap: &ArcSwap<PlayerRegistry>, player: &Arc<Player>) {
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = players_swap.load_full();
        if !index.matches(&current) {
            index.rebuild(&current);
        }
        let mut next = Vec::with_capacity(current.len() + 1);
        next.extend(current.iter().cloned());
        next.push(player.clone());
        let next = Arc::new(next);
        players_swap.store(next.clone());
        index.insert_entry(player.clone());
        index.registry = Arc::downgrade(&next);
    }

    /// Incrementally removes `player_uuid` from `players_swap` and the player spatial index.
    pub fn remove_player(
        &self,
        players_swap: &ArcSwap<PlayerRegistry>,
        player_uuid: Uuid,
    ) -> Option<Arc<Player>> {
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = players_swap.load_full();
        if !index.matches(&current) {
            index.rebuild(&current);
        }
        let mut next = Vec::with_capacity(current.len());
        let mut removed = None;
        for p in current.iter() {
            if removed.is_none() && p.gameprofile.id == player_uuid {
                removed = Some(p.clone());
            } else {
                next.push(p.clone());
            }
        }
        if removed.is_some() {
            let next = Arc::new(next);
            players_swap.store(next.clone());
            index.remove_by_uuid(player_uuid);
            index.registry = Arc::downgrade(&next);
        }
        removed
    }

    fn with_index<T>(
        &self,
        entities_swap: &ArcSwap<Registry>,
        query: impl FnOnce(&Index) -> T,
    ) -> T {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registry = entities_swap.load();
        if index.matches(&registry) {
            return query(&index);
        }
        drop(registry);
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registry = entities_swap.load();
        if !index.matches(&registry) {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::EntityIndexRebuild);
            pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::EntityIndexRebuilds);
            index.rebuild(&registry);
        }
        query(&index)
    }

    fn with_players<T>(
        &self,
        players_swap: &ArcSwap<PlayerRegistry>,
        query: impl FnOnce(&PlayerIndex) -> T,
    ) -> T {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registry = players_swap.load();
        if index.matches(&registry) {
            return query(&index);
        }
        drop(registry);
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registry = players_swap.load();
        if !index.matches(&registry) {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::EntityIndexRebuild);
            pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::EntityIndexRebuilds);
            index.rebuild(&registry);
        }
        query(&index)
    }

    /// Zero-allocation broad-phase query into a caller-provided reusable buffer,
    /// excluding `exclude_id` (used by `LivingEntity::push_entities`).
    pub fn collect_all_in_box_excluding(
        &self,
        entities_swap: &ArcSwap<Registry>,
        players_swap: &ArcSwap<PlayerRegistry>,
        area: BoundingBox,
        exclude_id: i32,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        out.clear();
        if !entities_swap.load().is_empty() {
            self.with_index(entities_swap, |index| {
                SCRATCH_SLOTS.with_borrow_mut(|scratch| {
                    index.collect_intersecting(&area, |_| true, false, scratch);
                    for &slot in scratch.iter() {
                        if index.ids[slot] != exclude_id
                            && let Some(ent) = &index.entities[slot]
                        {
                            out.push(ent.clone());
                        }
                    }
                });
            });
        }

        if !players_swap.load().is_empty() {
            self.with_players(players_swap, |pindex| {
                SCRATCH_SLOTS.with_borrow_mut(|scratch| {
                    pindex.collect_intersecting(&area, false, scratch);
                    for &slot in scratch.iter() {
                        if pindex.ids[slot] != exclude_id
                            && let Some(player) = &pindex.players[slot]
                        {
                            out.push(player.clone() as Arc<dyn EntityBase>);
                        }
                    }
                });
            });
        }
    }

    pub fn query(
        &self,
        entities_swap: &ArcSwap<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        self.query_types(entities_swap, area, |_| true)
    }

    /// Like [`Self::query`], limited to entity types that pass `matches`.
    pub fn query_types<F: Fn(&'static EntityType) -> bool>(
        &self,
        entities_swap: &ArcSwap<Registry>,
        area: BoundingBox,
        matches: F,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<F> {
        if entities_swap.load().is_empty() {
            return Vec::new().into_iter();
        }
        let mut results = Vec::new();
        self.with_index(entities_swap, |index| {
            SCRATCH_SLOTS.with_borrow_mut(|scratch| {
                index.collect_intersecting(&area, matches, true, scratch);
                results.reserve(scratch.len());
                for &slot in scratch.iter() {
                    if let Some(ent) = &index.entities[slot] {
                        results.push(ent.clone());
                    }
                }
            });
        });
        results.into_iter()
    }

    pub fn query_players(
        &self,
        players_swap: &ArcSwap<PlayerRegistry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<Player>> + use<> {
        if players_swap.load().is_empty() {
            return Vec::new().into_iter();
        }
        let mut results = Vec::new();
        self.with_players(players_swap, |index| {
            SCRATCH_SLOTS.with_borrow_mut(|scratch| {
                index.collect_intersecting(&area, true, scratch);
                results.reserve(scratch.len());
                for &slot in scratch.iter() {
                    if let Some(player) = &index.players[slot] {
                        results.push(player.clone());
                    }
                }
            });
        });
        results.into_iter()
    }

    /// Mobs with game event listeners whose body overlaps `area`, in list order.
    pub fn listeners(
        &self,
        entities_swap: &ArcSwap<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let mut results = Vec::new();
        self.with_index(entities_swap, |index| {
            for &slot in &index.listeners {
                if index.intersects(slot, &area)
                    && let Some(ent) = &index.entities[slot]
                {
                    results.push(ent.clone());
                }
            }
        });
        results.into_iter()
    }

    pub fn by_id(&self, entities_swap: &ArcSwap<Registry>, id: i32) -> Option<Arc<dyn EntityBase>> {
        self.with_index(entities_swap, |index| {
            let &slot = index.slots.get(&id)?;
            index.entities[slot].clone()
        })
    }

    /// The first entity with `uuid` in registry order, without a scan.
    pub fn by_uuid(
        &self,
        entities_swap: &ArcSwap<Registry>,
        uuid: Uuid,
    ) -> Option<Arc<dyn EntityBase>> {
        self.with_index(entities_swap, |index| {
            let &slot = index.uuids.get(&uuid)?;
            index.entities[slot].clone()
        })
    }

    pub fn player_by_id(
        &self,
        players_swap: &ArcSwap<PlayerRegistry>,
        id: i32,
    ) -> Option<Arc<Player>> {
        if players_swap.load().is_empty() {
            return None;
        }
        self.with_players(players_swap, |index| {
            let &slot = index.slots.get(&id)?;
            index.players[slot].clone()
        })
    }

    pub fn player_by_uuid(
        &self,
        players_swap: &ArcSwap<PlayerRegistry>,
        uuid: Uuid,
    ) -> Option<Arc<Player>> {
        if players_swap.load().is_empty() {
            return None;
        }
        self.with_players(players_swap, |index| {
            let &slot = index.uuids.get(&uuid)?;
            index.players[slot].clone()
        })
    }

    pub fn set_bounds(&self, entity_id: i32, bounds: &AtomicBoundingBox, area: BoundingBox) {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::EntityIndexCellCrossings);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }

    pub fn set_player_bounds(&self, entity_id: i32, bounds: &AtomicBoundingBox, area: BoundingBox) {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        Entity, ai::test_support::world, interaction::InteractionEntity, passive::cow::CowEntity,
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;

    fn ids(world: &super::super::World, area: &BoundingBox) -> Vec<i32> {
        world
            .get_entities_at_box(area)
            .iter()
            .map(|entity| entity.get_entity().entity_id)
            .collect()
    }

    #[tokio::test]
    async fn queries_follow_moves_resizes_and_registry_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let body = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.7, 64.0, 0.0),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![body.clone()]));
        let area = BoundingBox::new(
            Vector3::new(-4.2, 64.0, -0.1),
            Vector3::new(-4.1, 65.0, 0.1),
        );
        assert!(ids(&world, &area).is_empty());
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_some()
        );
        // A bound change within the same grid cells still changes exact membership.
        body.get_entity().set_pos(Vector3::new(-4.6, 64.0, 0.0));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(8.0, 64.0, 0.0));
        assert!(ids(&world, &area).is_empty());
        body.get_entity().bounding_box.store(BoundingBox::new(
            Vector3::new(-5.0, 64.0, -13.0),
            Vector3::new(21.0, 65.0, 13.0),
        ));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity()
            .set_pose(pumpkin_data::entity::EntityPose::Dying);
        assert!(ids(&world, &area).is_empty());
        let replacement = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        world.entities.store(Arc::new(vec![replacement.clone()]));
        assert_eq!(ids(&world, &area), [replacement.entity.entity_id]);
        assert!(
            world
                .get_entity_by_id(body.get_entity().entity_id)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(replacement.entity.entity_uuid)
                .is_some()
        );
        world.entities.store(Arc::new(Vec::new()));
        let removed = Arc::downgrade(&replacement);
        assert!(ids(&world, &area).is_empty());
        drop(replacement);
        assert!(removed.upgrade().is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queries_keep_order_and_coverage_across_cells_and_oversized_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let near = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-0.1, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        let wide = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(100.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        wide.set_width(220.0);
        world
            .entities
            .store(Arc::new(vec![wide.clone(), near.clone()]));
        let area = BoundingBox::new(Vector3::new(-1.0, 63.0, -1.0), Vector3::new(1.0, 66.0, 1.0));
        assert_eq!(
            ids(&world, &area),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        let huge = BoundingBox::new(
            Vector3::new(-1e20, -1e20, -1e20),
            Vector3::new(1e20, 1e20, 1e20),
        );
        assert_eq!(
            ids(&world, &huge),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        // Registry order can change independently of bounds, including island spawn ordering.
        world
            .entities
            .store(Arc::new(vec![near.clone(), wide.clone()]));
        assert_eq!(
            ids(&world, &area),
            [near.entity.entity_id, wide.entity.entity_id]
        );
        wide.set_width(1.0);
        assert_eq!(ids(&world, &area), [near.entity.entity_id]);
        let mut found = Vec::new();
        world.extend_entities_in_box_where(&mut found, usize::MAX, area, |_| true);
        assert_eq!(
            found
                .iter()
                .map(|entity| entity.get_entity().entity_id)
                .collect::<Vec<_>>(),
            [near.entity.entity_id]
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn transferred_bounds_update_the_destination_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let source_folder = tempfile::tempdir()?;
        let destination_folder = tempfile::tempdir()?;
        let source = world(&source_folder);
        let destination = world(&destination_folder);
        let body = CowEntity::new(Entity::new(
            source.clone(),
            Vector3::new(1.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let area = BoundingBox::new(Vector3::new(0.0, 63.0, -1.0), Vector3::new(2.0, 66.0, 1.0));
        source.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&source, &area), [body.get_entity().entity_id]);
        source.entities.store(Arc::new(Vec::new()));
        body.get_entity().set_world(destination.clone());
        destination.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&destination, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(20.0, 64.0, 0.0));
        assert!(ids(&source, &area).is_empty());
        assert!(ids(&destination, &area).is_empty());
        assert_eq!(
            ids(&destination, &area.expand(20.0, 0.0, 0.0)),
            [body.get_entity().entity_id]
        );
        source.level.shutdown().await;
        destination.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn incremental_insert_and_remove_recycle_slots_in_rank_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let a = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COW,
        ));
        let b = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.6, 64.0, 0.6),
            &EntityType::COW,
        ));
        let c = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.7, 64.0, 0.7),
            &EntityType::COW,
        ));
        assert!(world.add_entity_silent(a.clone()));
        assert!(world.add_entity_silent(b.clone()));
        let area = BoundingBox::new(Vector3::new(-1.0, 63.0, -1.0), Vector3::new(2.0, 66.0, 2.0));
        assert_eq!(
            ids(&world, &area),
            [a.get_entity().entity_id, b.get_entity().entity_id]
        );
        world.remove_entity(a.as_ref());
        // Adding `c` reuses `a`'s freed slot, yet `c` must sort AFTER `b`.
        assert!(world.add_entity_silent(c.clone()));
        assert_eq!(
            ids(&world, &area),
            [b.get_entity().entity_id, c.get_entity().entity_id]
        );
        assert!(world.get_entity_by_id(a.get_entity().entity_id).is_none());
        assert!(world.get_entity_by_id(c.get_entity().entity_id).is_some());
        world.level.shutdown().await;
        Ok(())
    }
}
