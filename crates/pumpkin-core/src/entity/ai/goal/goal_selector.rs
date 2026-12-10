use crate::entity::ai::goal::{Controls, Goal, GoalReach, PrioritizedGoal};
use crate::entity::mob::Mob;
use std::any::TypeId;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Condvar, Mutex, MutexGuard};

struct GoalEntry {
    id: u64,
    type_id: TypeId,
    priority: u8,
    controls: u8,
    running: bool,
    goal: PrioritizedGoal,
}

enum PendingOp {
    Add(GoalEntry),
    RemoveByType(TypeId),
    Clear,
}

struct SelectorState {
    next_id: u64,
    /// Flat inline goal slots. Moved onto the ticking thread's stack for the
    /// duration of `tick`/`tick_goals` so callbacks execute with zero per-goal
    /// locks, zero `Arc` refcounts, and zero `Condvar` wakes.
    entries: Vec<Option<GoalEntry>>,
    /// Entry ID currently owning each of the 4 control bits (0 = unowned).
    control_owners: [u64; 4],
    /// Currently running goal `TypeId`s so `is_running::<G>()` remains exact
    /// even when queried re-entrantly from inside a goal callback.
    running_types: Vec<(u64, TypeId)>,
    in_tick: bool,
    in_reach: bool,
    reach_cleared: bool,
    /// Deferred mutations queued while `in_tick` is true (re-entrant or concurrent).
    pending_ops: Vec<PendingOp>,
    /// Number of threads waiting on `state_cv` (0 in normal gameplay).
    waiters: u32,
}

impl Default for SelectorState {
    fn default() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
            control_owners: [0; 4],
            running_types: Vec::new(),
            in_tick: false,
            in_reach: false,
            reach_cleared: false,
            pending_ops: Vec::new(),
            waiters: 0,
        }
    }
}

impl SelectorState {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn set_running_type(&mut self, id: u64, type_id: TypeId, running: bool) {
        if running {
            if !self.running_types.iter().any(|&(eid, _)| eid == id) {
                self.running_types.push((id, type_id));
            }
        } else {
            self.running_types.retain(|&(eid, _)| eid != id);
        }
    }
}

/// Flat single-lock goal scheduler with lock-free empty fast-exit, lock-free
/// disabled control bitmask, and deferred re-entrant mutation handling.
pub struct GoalSelector {
    state: Mutex<SelectorState>,
    state_cv: Condvar,
    /// Bitmask of disabled [`Controls`] bits (bits 0..4). Lock-free read/write.
    disabled_controls: AtomicU8,
    /// Approximate live goal count for O(1) lock-free empty checks.
    goal_count: AtomicU32,
    /// Number of currently running goals for O(1) lock-free `is_running` fast-exit.
    running_count: AtomicU32,
    /// Set whenever a re-entrant or concurrent mutation is queued while `in_tick`.
    has_pending_ops: AtomicBool,
}

impl Default for GoalSelector {
    fn default() -> Self {
        Self {
            state: Mutex::new(SelectorState::default()),
            state_cv: Condvar::new(),
            disabled_controls: AtomicU8::new(0),
            goal_count: AtomicU32::new(0),
            running_count: AtomicU32::new(0),
            has_pending_ops: AtomicBool::new(false),
        }
    }
}

/// Local checkout of [`GoalSelector`] state for the duration of one `tick` or `tick_goals`.
/// Restores state back into `GoalSelector::state` on normal completion or unwind.
struct TickCheckout<'a> {
    selector: &'a GoalSelector,
    entries: Vec<Option<GoalEntry>>,
    control_owners: [u64; 4],
    deferred_adds: Vec<GoalEntry>,
    any_removed: bool,
    completed: bool,
}

impl Drop for TickCheckout<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // Unwind path: restore whatever remains so the selector never loses ownership.
        if self.any_removed {
            self.entries.retain(Option::is_some);
        }
        for added in self.deferred_adds.drain(..) {
            self.entries.push(Some(added));
        }
        let mut state = self.selector.lock_state();
        state.entries = std::mem::take(&mut self.entries);
        state.control_owners = self.control_owners;
        state.in_tick = false;
        self.selector
            .goal_count
            .store(state.entries.len() as u32, Release);
        if state.waiters > 0 {
            self.selector.state_cv.notify_all();
        }
    }
}

impl TickCheckout<'_> {
    fn finish(mut self, mob: &dyn Mob) {
        // Drain any pending ops that arrived just before checkin so concurrent
        // `clear()` / `add_goal()` calls finish cleanly.
        loop {
            if self.selector.has_pending_ops.load(Acquire) {
                self.drain_pending_ops(mob);
            }
            let mut state = self.selector.lock_state();
            if !state.pending_ops.is_empty() {
                drop(state);
                self.drain_pending_ops(mob);
                continue;
            }
            if self.any_removed {
                self.entries.retain(Option::is_some);
            }
            for added in self.deferred_adds.drain(..) {
                self.entries.push(Some(added));
            }
            let live_count = self.entries.len() as u32;
            state.entries = std::mem::take(&mut self.entries);
            state.control_owners = self.control_owners;
            state.in_tick = false;
            self.selector.goal_count.store(live_count, Release);
            if state.waiters > 0 {
                self.selector.state_cv.notify_all();
            }
            self.completed = true;
            return;
        }
    }

    #[inline]
    fn check_pending(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().process_navigation_updates();
        if self.selector.has_pending_ops.load(Acquire) {
            self.drain_pending_ops(mob);
        }
    }

    #[cold]
    fn drain_pending_ops(&mut self, mob: &dyn Mob) {
        loop {
            let ops = {
                let mut state = self.selector.lock_state();
                self.selector.has_pending_ops.store(false, Release);
                if state.pending_ops.is_empty() {
                    return;
                }
                std::mem::take(&mut state.pending_ops)
            };
            let mut to_stop: Vec<GoalEntry> = Vec::new();
            for op in ops {
                match op {
                    PendingOp::Add(entry) => {
                        self.deferred_adds.push(entry);
                    }
                    PendingOp::RemoveByType(type_id) => {
                        for slot in &mut self.entries {
                            if slot.as_ref().is_some_and(|e| e.type_id == type_id)
                                && let Some(entry) = slot.take()
                            {
                                self.any_removed = true;
                                for owner in &mut self.control_owners {
                                    if *owner == entry.id {
                                        *owner = 0;
                                    }
                                }
                                if entry.running {
                                    self.selector.record_running(entry.id, entry.type_id, false);
                                    to_stop.push(entry);
                                }
                            }
                        }
                        self.deferred_adds.retain(|e| e.type_id != type_id);
                    }
                    PendingOp::Clear => {
                        for slot in &mut self.entries {
                            if let Some(entry) = slot.take() {
                                self.any_removed = true;
                                if entry.running {
                                    self.selector.record_running(entry.id, entry.type_id, false);
                                    to_stop.push(entry);
                                }
                            }
                        }
                        self.control_owners = [0; 4];
                        self.deferred_adds.clear();
                    }
                }
            }
            for mut entry in to_stop {
                entry.running = false;
                entry.goal.stop(mob);
            }
        }
    }

    fn find_entry_index_by_id(&self, id: u64) -> Option<usize> {
        if id == 0 {
            return None;
        }
        self.entries
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|e| e.id == id))
    }

    fn is_candidate(&self, idx: usize) -> bool {
        let Some(entry) = self.entries[idx].as_ref() else {
            return false;
        };
        if entry.running {
            return false;
        }
        let disabled = self.selector.disabled_controls.load(Relaxed);
        (entry.controls & disabled) == 0
    }

    fn can_replace_all(&mut self, idx: usize, mob: &dyn Mob) -> bool {
        if !self.is_candidate(idx) {
            return false;
        }
        let (entry_priority, entry_controls) = {
            let Some(entry) = self.entries[idx].as_ref() else {
                return false;
            };
            (entry.priority, entry.controls)
        };
        if entry_controls == 0 {
            return true;
        }
        for control in Controls::ITER {
            if (entry_controls & control.bits()) == 0 {
                continue;
            }
            let owner_id = self.control_owners[control.idx()];
            if owner_id == 0 {
                continue;
            }
            let Some(owner_idx) = self.find_entry_index_by_id(owner_id) else {
                continue;
            };
            let (owner_priority, can_stop) = {
                let Some(owner) = self.entries[owner_idx].as_ref() else {
                    continue;
                };
                if owner.priority <= entry_priority {
                    return false;
                }
                pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::GoalSelectorCalls);
                (owner.priority, owner.goal.can_stop())
            };
            let _ = owner_priority;
            self.check_pending(mob);
            if !self.is_candidate(idx) {
                return false;
            }
            if self.control_owners[control.idx()] == owner_id && !can_stop {
                return false;
            }
        }
        true
    }

    fn stop_entry(&mut self, idx: usize, mob: &dyn Mob) {
        let Some(entry) = self.entries[idx].as_mut() else {
            return;
        };
        if !entry.running {
            return;
        }
        let id = entry.id;
        let type_id = entry.type_id;
        entry.running = false;
        self.selector.record_running(id, type_id, false);
        pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::GoalSelectorCalls);
        entry.goal.stop(mob);
        entry.controls = entry.goal.controls().bits();
        entry.running = entry.goal.running;
        self.check_pending(mob);
    }

    fn tick_running(&mut self, mob: &dyn Mob, tick_all: bool) {
        for idx in 0..self.entries.len() {
            let should_tick = self.entries[idx].as_ref().is_some_and(|e| {
                e.running && e.goal.running && (tick_all || e.goal.should_run_every_tick())
            });
            if !should_tick {
                continue;
            }
            if let Some(entry) = self.entries[idx].as_mut() {
                pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::GoalSelectorCalls);
                entry.goal.tick(mob);
                entry.controls = entry.goal.controls().bits();
                let now_running = entry.goal.running;
                if now_running != entry.running {
                    let id = entry.id;
                    let type_id = entry.type_id;
                    entry.running = now_running;
                    self.selector.record_running(id, type_id, now_running);
                }
            }
            self.check_pending(mob);
        }
    }
}

impl GoalSelector {
    fn lock_state(&self) -> MutexGuard<'_, SelectorState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_running(&self, id: u64, type_id: TypeId, running: bool) {
        let mut state = self.lock_state();
        state.set_running_type(id, type_id, running);
        self.running_count
            .store(state.running_types.len() as u32, Release);
    }

    fn checkout_for_tick(&self) -> Option<TickCheckout<'_>> {
        let mut state = self.lock_state();
        while state.in_tick || state.in_reach {
            state.waiters += 1;
            state = self
                .state_cv
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.waiters -= 1;
        }
        if state.entries.is_empty() && state.pending_ops.is_empty() {
            return None;
        }
        let entries = std::mem::take(&mut state.entries);
        let control_owners = state.control_owners;
        state.in_tick = true;
        drop(state);
        Some(TickCheckout {
            selector: self,
            entries,
            control_owners,
            deferred_adds: Vec::new(),
            any_removed: false,
            completed: false,
        })
    }

    pub fn add_goal<G: Goal + 'static>(&self, priority: u8, goal: Box<G>) {
        let goal = PrioritizedGoal::new(TypeId::of::<G>(), priority, goal);
        let controls = goal.controls().bits();
        let mut state = self.lock_state();
        let id = state.alloc_id();
        let entry = GoalEntry {
            id,
            type_id: goal.type_id,
            priority,
            controls,
            running: false,
            goal,
        };
        if state.in_tick {
            state.pending_ops.push(PendingOp::Add(entry));
            self.has_pending_ops.store(true, Release);
            self.goal_count.fetch_add(1, Release);
        } else {
            state.entries.push(Some(entry));
            self.goal_count.store(state.entries.len() as u32, Release);
        }
    }

    pub fn remove_goal<G: Goal + 'static>(&self, mob: &dyn Mob) {
        self.remove_goal_by_type_id(TypeId::of::<G>(), mob);
    }

    pub fn remove_goal_by_type_id(&self, type_id: TypeId, mob: &dyn Mob) {
        let mut state = self.lock_state();
        if state.in_tick {
            state.pending_ops.push(PendingOp::RemoveByType(type_id));
            self.has_pending_ops.store(true, Release);
            return;
        }
        if state.in_reach {
            state.reach_cleared = true;
            state.waiters += 1;
            while state.in_reach {
                state = self
                    .state_cv
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            state.waiters -= 1;
        }
        let mut retired = Vec::new();
        state.entries.retain_mut(|slot| {
            if slot.as_ref().is_some_and(|e| e.type_id == type_id) {
                if let Some(entry) = slot.take() {
                    retired.push(entry);
                }
                false
            } else {
                true
            }
        });
        for entry in &retired {
            for owner in &mut state.control_owners {
                if *owner == entry.id {
                    *owner = 0;
                }
            }
            if entry.running {
                state.set_running_type(entry.id, entry.type_id, false);
            }
        }
        self.goal_count.store(state.entries.len() as u32, Release);
        self.running_count
            .store(state.running_types.len() as u32, Release);
        drop(state);
        for mut entry in retired {
            if entry.running {
                entry.goal.stop(mob);
            }
        }
    }

    pub fn clear(&self, mob: &dyn Mob) {
        let mut state = self.lock_state();
        if state.in_tick {
            state.pending_ops.push(PendingOp::Clear);
            self.has_pending_ops.store(true, Release);
            self.goal_count.store(0, Release);
            return;
        }
        if state.in_reach {
            state.reach_cleared = true;
            // Report empty immediately while waiting for `tick_reach` to finish,
            // then stop retired goals on this removing thread.
            self.goal_count.store(0, Release);
            state.waiters += 1;
            while state.in_reach {
                state = self
                    .state_cv
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            state.waiters -= 1;
        }
        let retired = std::mem::take(&mut state.entries);
        state.control_owners = [0; 4];
        state.running_types.clear();
        self.goal_count.store(0, Release);
        self.running_count.store(0, Release);
        drop(state);
        for mut entry in retired.into_iter().flatten() {
            if entry.running {
                entry.goal.stop(mob);
            }
        }
    }

    /// Adds the reach of every registered goal; `None` if one is unaudited or busy.
    pub(in crate::entity) fn tick_reach(
        selector: &Self,
        mob: &dyn Mob,
        reach: &mut GoalReach,
    ) -> Option<()> {
        if selector.goal_count.load(Acquire) == 0 {
            return Some(());
        }
        let entries = {
            let mut state = selector.lock_state();
            if state.in_tick || state.in_reach {
                return None;
            }
            state.in_reach = true;
            state.reach_cleared = false;
            std::mem::take(&mut state.entries)
        };
        let mut result = Some(());
        for entry in entries.iter().flatten() {
            let Some(report) = entry.goal.tick_reach(mob, entry.goal.running) else {
                result = None;
                break;
            };
            reach.add(report);
        }
        let mut state = selector.lock_state();
        let cleared = state.reach_cleared;
        state.entries = entries;
        state.in_reach = false;
        if state.waiters > 0 {
            selector.state_cv.notify_all();
        }
        drop(state);
        if cleared { None } else { result }
    }

    /// Runs one selector pass. Scheduler entry points must not be called from callbacks.
    #[expect(
        clippy::too_many_lines,
        reason = "three-phase goal tick keeps stop/start/tick sequence contiguous"
    )]
    pub(in crate::entity) fn tick(selector: &Self, mob: &dyn Mob) {
        if selector.goal_count.load(Relaxed) == 0 && !selector.has_pending_ops.load(Acquire) {
            return;
        }
        let Some(mut checkout) = selector.checkout_for_tick() else {
            return;
        };
        checkout.check_pending(mob);

        // Phase 1: stop running goals whose controls were disabled or that can no longer continue.
        for idx in 0..checkout.entries.len() {
            let (is_running, controls) = match checkout.entries[idx].as_ref() {
                Some(entry) => (entry.running, entry.controls),
                None => continue,
            };
            if !is_running {
                continue;
            }
            let disabled = selector.disabled_controls.load(Relaxed);
            let should_stop = if (controls & disabled) != 0 {
                true
            } else {
                let keep = if let Some(entry) = checkout.entries[idx].as_mut() {
                    pumpkin_profiler::profile_count!(
                        pumpkin_profiler::CounterId::GoalSelectorCalls
                    );
                    let keep = entry.goal.should_continue(mob);
                    entry.controls = entry.goal.controls().bits();
                    keep
                } else {
                    true
                };
                checkout.check_pending(mob);
                !keep
            };
            if should_stop {
                checkout.stop_entry(idx, mob);
            }
        }

        // Release controls whose owners are no longer running (or were removed).
        for owner in &mut checkout.control_owners {
            let id = *owner;
            if id == 0 {
                continue;
            }
            let still_running = checkout
                .entries
                .iter()
                .flatten()
                .any(|e| e.id == id && e.running);
            if !still_running {
                *owner = 0;
            }
        }

        // Phase 2: start eligible idle goals that can displace lower-priority owners.
        for idx in 0..checkout.entries.len() {
            if !checkout.is_candidate(idx) {
                continue;
            }
            if !checkout.can_replace_all(idx, mob) {
                continue;
            }
            let wants_start = if let Some(entry) = checkout.entries[idx].as_mut() {
                pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::GoalSelectorCalls);
                let ok = entry.goal.can_start(mob);
                entry.controls = entry.goal.controls().bits();
                ok
            } else {
                false
            };
            checkout.check_pending(mob);
            if !wants_start || !checkout.can_replace_all(idx, mob) {
                continue;
            }

            let entry_controls = match checkout.entries[idx].as_ref() {
                Some(entry) => entry.controls,
                None => continue,
            };

            // Displace owners of each control bit this goal uses. Note that displaced
            // goals keep their *other* control bits locked for the rest of this pass,
            // matching vanilla `GoalSelector.tick`.
            if entry_controls != 0 {
                for control in Controls::ITER {
                    if !checkout.is_candidate(idx) {
                        break;
                    }
                    if (entry_controls & control.bits()) == 0 {
                        continue;
                    }
                    let owner_id = checkout.control_owners[control.idx()];
                    if let Some(owner_idx) = checkout.find_entry_index_by_id(owner_id) {
                        checkout.stop_entry(owner_idx, mob);
                    }
                }
            }

            if !checkout.is_candidate(idx) {
                continue;
            }
            let (entry_id, entry_type_id, current_controls) = match checkout.entries[idx].as_ref() {
                Some(entry) => (entry.id, entry.type_id, entry.controls),
                None => continue,
            };
            if current_controls != 0 {
                for control in Controls::ITER {
                    if (current_controls & control.bits()) != 0 {
                        checkout.control_owners[control.idx()] = entry_id;
                    }
                }
            }
            if let Some(entry) = checkout.entries[idx].as_mut() {
                entry.running = true;
                selector.record_running(entry_id, entry_type_id, true);
                pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::GoalSelectorCalls);
                entry.goal.start(mob);
                entry.controls = entry.goal.controls().bits();
                let now_running = entry.goal.running;
                if !now_running {
                    entry.running = false;
                    selector.record_running(entry_id, entry_type_id, false);
                }
            }
            checkout.check_pending(mob);
        }

        // Phase 3: tick all running goals.
        checkout.tick_running(mob, true);
        checkout.finish(mob);
        mob.get_mob_entity().process_navigation_updates();
    }

    pub(in crate::entity) fn tick_goals(selector: &Self, mob: &dyn Mob, tick_all: bool) {
        if selector.running_count.load(Relaxed) == 0 && !selector.has_pending_ops.load(Acquire) {
            return;
        }
        let Some(mut checkout) = selector.checkout_for_tick() else {
            return;
        };
        checkout.check_pending(mob);
        checkout.tick_running(mob, tick_all);
        checkout.finish(mob);
        mob.get_mob_entity().process_navigation_updates();
    }

    /// Whether a registered goal of type `G` is running.
    pub fn is_running<G: Goal + 'static>(&self) -> bool {
        if self.running_count.load(Acquire) == 0 {
            return false;
        }
        let type_id = TypeId::of::<G>();
        self.lock_state()
            .running_types
            .iter()
            .any(|&(_, tid)| tid == type_id)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.goal_count.load(Acquire) == 0
    }

    #[cfg(test)]
    fn len_for_test(&self) -> usize {
        self.goal_count.load(Acquire) as usize
    }

    pub fn disable_control(&self, control: Controls) {
        self.set_control_enabled(control, false);
    }

    pub fn enable_control(&self, control: Controls) {
        self.set_control_enabled(control, true);
    }

    pub fn set_control_enabled(&self, control: Controls, enabled: bool) {
        if enabled {
            self.disabled_controls.fetch_and(!control.bits(), Release);
        } else {
            self.disabled_controls.fetch_or(control.bits(), Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;

    use super::*;
    use crate::entity::{Entity, ai::test_support::world, mob::MobEntity};
    use crate::world::World;

    struct ProbeMob(MobEntity);

    impl Mob for ProbeMob {
        fn get_mob_entity(&self) -> &MobEntity {
            &self.0
        }
    }

    fn probe(folder: &tempfile::TempDir) -> (Arc<World>, ProbeMob) {
        let world = world(folder);
        let mob = ProbeMob(MobEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::ZOMBIE,
        )));
        (world, mob)
    }

    #[derive(Default)]
    struct Counts {
        starts: AtomicUsize,
        ticks: AtomicUsize,
        stops: AtomicUsize,
    }

    struct CountGoal {
        counts: Arc<Counts>,
        enabled: Option<Arc<AtomicBool>>,
        controls: Controls,
        clear_on_stop: bool,
    }

    fn count_goal(counts: Arc<Counts>) -> CountGoal {
        CountGoal {
            counts,
            enabled: None,
            controls: Controls::empty(),
            clear_on_stop: false,
        }
    }

    impl Goal for CountGoal {
        fn can_start(&mut self, _mob: &dyn Mob) -> bool {
            self.enabled
                .as_ref()
                .is_none_or(|enabled| enabled.load(Ordering::Relaxed))
        }
        fn start(&mut self, _mob: &dyn Mob) {
            self.counts.starts.fetch_add(1, Ordering::Relaxed);
        }
        fn tick(&mut self, _mob: &dyn Mob) {
            self.counts.ticks.fetch_add(1, Ordering::Relaxed);
        }
        fn stop(&mut self, mob: &dyn Mob) {
            self.counts.stops.fetch_add(1, Ordering::Relaxed);
            if self.clear_on_stop {
                mob.get_mob_entity().clear_ai_goals(mob);
            }
        }
        fn controls(&self) -> Controls {
            self.controls
        }
    }

    struct ClearGoal {
        events: Arc<Mutex<Vec<&'static str>>>,
        replacement: Option<Arc<Counts>>,
    }

    impl Goal for ClearGoal {
        fn can_start(&mut self, _mob: &dyn Mob) -> bool {
            true
        }
        fn tick(&mut self, mob: &dyn Mob) {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("tick");
            mob.get_mob_entity().clear_ai_goals(mob);
            if let Some(replacement) = &self.replacement {
                mob.get_mob_entity()
                    .add_goal(0, count_goal(replacement.clone()));
            }
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("return");
        }
        fn stop(&mut self, _mob: &dyn Mob) {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("stop");
        }
    }

    struct RemoveWhileChecking(Arc<Counts>);

    impl Goal for RemoveWhileChecking {
        fn can_start(&mut self, mob: &dyn Mob) -> bool {
            mob.get_mob_entity().goals_selector.remove_goal::<Self>(mob);
            true
        }
        fn start(&mut self, _mob: &dyn Mob) {
            self.0.starts.fetch_add(1, Ordering::Relaxed);
        }
        fn tick(&mut self, _mob: &dyn Mob) {
            self.0.ticks.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct DisableWhileChecking(Arc<Counts>);

    impl Goal for DisableWhileChecking {
        fn can_start(&mut self, mob: &dyn Mob) -> bool {
            mob.get_mob_entity()
                .goals_selector
                .disable_control(Controls::MOVE);
            true
        }
        fn start(&mut self, _mob: &dyn Mob) {
            self.0.starts.fetch_add(1, Ordering::Relaxed);
        }
        fn controls(&self) -> Controls {
            Controls::MOVE
        }
    }

    #[tokio::test]
    async fn clear_from_a_running_callback_stops_each_goal_once_without_restoring_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let events = Arc::new(Mutex::new(Vec::new()));
        let other = Arc::new(Counts::default());
        mob.0.add_goal(
            0,
            ClearGoal {
                events: events.clone(),
                replacement: None,
            },
        );
        mob.0.add_goal(1, count_goal(other.clone()));

        mob.0.server_ai_step(&mob, &mob);
        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(
            *events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["tick", "return", "stop"]
        );
        assert_eq!(other.starts.load(Ordering::Relaxed), 1);
        assert_eq!(other.ticks.load(Ordering::Relaxed), 0);
        assert_eq!(other.stops.load(Ordering::Relaxed), 1);
        assert!(mob.0.goals_selector.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn replacement_registered_by_a_callback_survives_and_starts_next_pass()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let events = Arc::new(Mutex::new(Vec::new()));
        let replacement = Arc::new(Counts::default());
        mob.0.add_goal(
            0,
            ClearGoal {
                events: events.clone(),
                replacement: Some(replacement.clone()),
            },
        );

        mob.0.server_ai_step(&mob, &mob);
        let first_starts = replacement.starts.load(Ordering::Relaxed);
        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(first_starts, 0);
        assert_eq!(replacement.starts.load(Ordering::Relaxed), 1);
        assert_eq!(replacement.ticks.load(Ordering::Relaxed), 1);
        assert_eq!(
            *events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["tick", "return", "stop"]
        );
        assert_eq!(mob.0.goals_selector.len_for_test(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn removal_during_can_start_never_starts_the_removed_goal()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let removed = Arc::new(Counts::default());
        let other = Arc::new(Counts::default());
        mob.0.add_goal(0, RemoveWhileChecking(removed.clone()));
        mob.0.add_goal(1, count_goal(other.clone()));

        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(removed.starts.load(Ordering::Relaxed), 0);
        assert_eq!(removed.ticks.load(Ordering::Relaxed), 0);
        assert_eq!(other.ticks.load(Ordering::Relaxed), 1);
        assert_eq!(mob.0.goals_selector.len_for_test(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn displaced_stop_callback_cannot_restore_a_cleared_candidate()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let old = Arc::new(Counts::default());
        let candidate = Arc::new(Counts::default());
        let enabled = Arc::new(AtomicBool::new(false));
        mob.0.add_goal(
            5,
            CountGoal {
                counts: old.clone(),
                enabled: None,
                controls: Controls::MOVE,
                clear_on_stop: true,
            },
        );
        mob.0.add_goal(
            0,
            CountGoal {
                counts: candidate.clone(),
                enabled: Some(enabled.clone()),
                controls: Controls::MOVE,
                clear_on_stop: false,
            },
        );

        mob.0.server_ai_step(&mob, &mob);
        enabled.store(true, Ordering::Relaxed);
        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(old.stops.load(Ordering::Relaxed), 1);
        assert_eq!(candidate.starts.load(Ordering::Relaxed), 0);
        assert_eq!(candidate.ticks.load(Ordering::Relaxed), 0);
        assert!(mob.0.goals_selector.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn controls_disabled_by_can_start_are_rechecked_before_start()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let candidate = Arc::new(Counts::default());
        mob.0.add_goal(0, DisableWhileChecking(candidate.clone()));

        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(candidate.starts.load(Ordering::Relaxed), 0);
        assert_eq!(mob.0.goals_selector.len_for_test(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn goal_displaced_this_pass_keeps_its_other_controls_locked()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let displaced = Arc::new(Counts::default());
        let mover = Arc::new(Counts::default());
        let looker = Arc::new(Counts::default());
        let enabled = Arc::new(AtomicBool::new(false));
        let goal = |priority, counts: &Arc<Counts>, enabled: Option<&Arc<AtomicBool>>, controls| {
            mob.0.add_goal(
                priority,
                CountGoal {
                    counts: counts.clone(),
                    enabled: enabled.cloned(),
                    controls,
                    clear_on_stop: false,
                },
            );
        };
        goal(2, &displaced, None, Controls::MOVE | Controls::LOOK);
        goal(1, &mover, Some(&enabled), Controls::MOVE);
        goal(3, &looker, Some(&enabled), Controls::LOOK);

        mob.0.server_ai_step(&mob, &mob);
        enabled.store(true, Ordering::Relaxed);
        mob.0.server_ai_step(&mob, &mob);
        let looker_starts = looker.starts.load(Ordering::Relaxed);
        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(displaced.stops.load(Ordering::Relaxed), 1);
        assert_eq!(mover.starts.load(Ordering::Relaxed), 1);
        assert_eq!(looker_starts, 0);
        assert_eq!(looker.starts.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn target_callback_clear_prevents_regular_goals_from_starting()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let regular = Arc::new(Counts::default());
        mob.0.add_target_goal(
            0,
            ClearGoal {
                events: Arc::default(),
                replacement: None,
            },
        );
        mob.0.add_goal(0, count_goal(regular.clone()));

        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(regular.starts.load(Ordering::Relaxed), 0);
        assert_eq!(regular.ticks.load(Ordering::Relaxed), 0);
        Ok(())
    }

    struct BlockingGoal {
        entered: std::sync::mpsc::Sender<()>,
        resume: Mutex<std::sync::mpsc::Receiver<()>>,
        counts: Arc<Counts>,
    }

    struct BlockingReachGoal {
        entered: std::sync::mpsc::Sender<()>,
        resume: Mutex<std::sync::mpsc::Receiver<()>>,
        stopped_on: Arc<Mutex<Vec<std::thread::ThreadId>>>,
    }

    impl Goal for BlockingReachGoal {
        fn can_start(&mut self, _mob: &dyn Mob) -> bool {
            true
        }

        fn tick_reach(&self, _mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
            self.entered.send(()).ok()?;
            self.resume
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(std::time::Duration::from_secs(5))
                .ok()?;
            Some(GoalReach::default())
        }

        fn stop(&mut self, _mob: &dyn Mob) {
            self.stopped_on
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(std::thread::current().id());
        }
    }

    #[tokio::test]
    async fn clearing_a_reported_goal_stops_it_on_the_removing_thread()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let stopped_on = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        mob.0.add_goal(
            0,
            BlockingReachGoal {
                entered: entered_tx,
                resume: Mutex::new(resume_rx),
                stopped_on: stopped_on.clone(),
            },
        );
        mob.0.server_ai_step(&mob, &mob);
        std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let report = scope.spawn(|| {
                GoalSelector::tick_reach(&mob.0.goals_selector, &mob, &mut GoalReach::default())
            });
            entered_rx.recv_timeout(std::time::Duration::from_secs(5))?;
            let clear = scope.spawn(|| mob.0.clear_ai_goals(&mob));
            let clear_thread = clear.thread().id();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !mob.0.goals_selector.is_empty() {
                assert!(std::time::Instant::now() < deadline, "goal was not retired");
                std::thread::yield_now();
            }
            resume_tx.send(())?;
            assert!(report.join().is_ok());
            assert!(clear.join().is_ok());
            assert_eq!(
                *stopped_on
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                [clear_thread]
            );
            Ok(())
        })?;
        world.level.shutdown().await;
        Ok(())
    }

    impl Goal for BlockingGoal {
        fn can_start(&mut self, _mob: &dyn Mob) -> bool {
            true
        }
        fn tick(&mut self, _mob: &dyn Mob) {
            assert!(self.entered.send(()).is_ok());
            assert!(
                self.resume
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok()
            );
        }
        fn stop(&mut self, _mob: &dyn Mob) {
            self.counts.stops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn concurrent_clear_stops_inflight_goal_on_return_and_keeps_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (world, mob) = probe(&folder);
        let counts = Arc::new(Counts::default());
        let replacement = Arc::new(Counts::default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        mob.0.add_goal(
            0,
            BlockingGoal {
                entered: entered_tx,
                resume: Mutex::new(resume_rx),
                counts: counts.clone(),
            },
        );
        std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let step = scope.spawn(|| mob.0.server_ai_step(&mob, &mob));
            entered_rx.recv_timeout(std::time::Duration::from_secs(5))?;
            mob.0.clear_ai_goals(&mob);
            mob.0.add_goal(0, count_goal(replacement.clone()));
            let stops_before_return = counts.stops.load(Ordering::Relaxed);
            resume_tx.send(())?;
            assert!(step.join().is_ok());
            assert_eq!(stops_before_return, 0);
            Ok(())
        })?;
        mob.0.server_ai_step(&mob, &mob);
        world.level.shutdown().await;

        assert_eq!(counts.stops.load(Ordering::Relaxed), 1);
        assert_eq!(replacement.starts.load(Ordering::Relaxed), 1);
        assert_eq!(replacement.ticks.load(Ordering::Relaxed), 1);
        Ok(())
    }
}
