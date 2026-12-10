//! Alternate Current single-pass redstone wire power graph evaluator.
//!
//! Replaces vanilla's recursive per-wire neighbor-flood (`O(N * 15 * 42)` updates on a wire
//! network turning off) with a directed power-graph fixed-point solve:
//! 1. O(1) quick check: if the root wire's incoming signal already equals its current power,
//!    return immediately without touching the network.
//! 2. Directed graph discovery + 15-level Dial's bucket propagation computes every affected
//!    wire's exact final power in a single pass, respecting one-way transparent step-up diodes.
//! 3. Each changed wire's block state is written once (`NOTIFY_LISTENERS | UPDATE_KNOWN_SHAPE`),
//!    adjacent observers receive shape updates, and deduplicated neighbor updates are emitted
//!    only to non-wire blocks outside the solved network.

use std::cell::RefCell;
use std::sync::Arc;

use pumpkin_data::block_properties::RedstoneWireLikeProperties;
use pumpkin_data::{Block, BlockDirection, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::plugin::api::events::block::block_physics::BlockPhysicsEvent;
use crate::world::World;

use super::redstone_wire::{calculate_target_strength, get_block_signal};

const SIGNAL_MAX: usize = 15;
type RedstoneWireProperties = RedstoneWireLikeProperties;

struct WireNode {
    pos: BlockPos,
    wire: RedstoneWireProperties,
    old_power: u8,
    new_power: u8,
    edge_start: u32,
    edge_len: u8,
}

struct WireSolver {
    node_map: FxHashMap<BlockPos, u32>,
    nodes: Vec<WireNode>,
    edges: Vec<u32>,
    bfs_queue: Vec<u32>,
    buckets: [Vec<u32>; SIGNAL_MAX + 1],
    changed_indices: Vec<u32>,
    observer_updates: Vec<(BlockPos, BlockDirection)>,
    notify_seen: FxHashSet<BlockPos>,
    notify_targets: Vec<BlockPos>,
}

impl WireSolver {
    fn new() -> Self {
        Self {
            node_map: FxHashMap::default(),
            nodes: Vec::with_capacity(256),
            edges: Vec::with_capacity(1024),
            bfs_queue: Vec::with_capacity(256),
            buckets: std::array::from_fn(|_| Vec::with_capacity(32)),
            changed_indices: Vec::with_capacity(256),
            observer_updates: Vec::with_capacity(32),
            notify_seen: FxHashSet::default(),
            notify_targets: Vec::with_capacity(512),
        }
    }

    fn clear(&mut self) {
        self.node_map.clear();
        self.nodes.clear();
        self.edges.clear();
        self.bfs_queue.clear();
        for bucket in &mut self.buckets {
            bucket.clear();
        }
        self.changed_indices.clear();
        self.observer_updates.clear();
        self.notify_seen.clear();
        self.notify_targets.clear();
    }

    #[inline]
    fn push_node(
        &mut self,
        pos: BlockPos,
        wire: RedstoneWireProperties,
        old_power: u8,
        new_power: u8,
    ) -> u32 {
        let idx = self.nodes.len() as u32;
        self.node_map.insert(pos, idx);
        self.nodes.push(WireNode {
            pos,
            wire,
            old_power,
            new_power,
            edge_start: 0,
            edge_len: 0,
        });
        idx
    }
}

thread_local! {
    static SOLVER_POOL: RefCell<Vec<WireSolver>> = const { RefCell::new(Vec::new()) };
}

struct PooledSolver(Option<WireSolver>);

impl PooledSolver {
    fn acquire() -> WireSolver {
        let mut solver = SOLVER_POOL
            .with(|pool| pool.borrow_mut().pop())
            .unwrap_or_else(WireSolver::new);
        solver.clear();
        solver
    }
}

impl Drop for PooledSolver {
    fn drop(&mut self) {
        if let Some(mut solver) = self.0.take() {
            solver.clear();
            let _ = SOLVER_POOL.try_with(|pool| {
                let mut guard = pool.borrow_mut();
                if guard.len() < 4 {
                    guard.push(solver);
                }
            });
        }
    }
}

/// Invokes `f(neighbor_pos, neighbor_state_id)` for every redstone wire `v` whose vanilla
/// `get_incoming_wire_signal(world, v)` reads power from the wire at `pos`.
///
/// Respects Minecraft's asymmetric transparent-block step-up diodes (e.g., glowstone/top-slab
/// ladders transmit power upward but not downward).
#[inline]
fn for_each_outgoing_wire(world: &World, pos: BlockPos, mut f: impl FnMut(BlockPos, BlockStateId)) {
    let up_solid = world.get_block_state(&pos.up()).is_solid_block();
    let down_solid = world.get_block_state(&pos.down()).is_solid_block();

    for direction in BlockDirection::horizontal() {
        let side_pos = pos.offset(direction.to_offset());
        let (side_block, side_state) = world.get_block_and_state(&side_pos);

        // Same level: always symmetric. Another redstone wire cannot sit directly above or below
        // a wire (wire is not a valid support surface), so we can skip step-up/down checks here.
        if side_block == &Block::REDSTONE_WIRE {
            f(side_pos, side_state.id);
            continue;
        }

        // Step UP (`side_pos.up()`): `side_pos.up()` checks `pos.up()`, which must be non-solid.
        if !up_solid && side_block != &Block::AIR {
            let up_pos = side_pos.up();
            let (up_block, up_state) = world.get_block_and_state(&up_pos);
            if up_block == &Block::REDSTONE_WIRE {
                f(up_pos, up_state.id);
            }
        }

        // Step DOWN (`side_pos.down()`): `side_pos.down()` checks `!is_solid(side_pos)` and
        // `is_solid(pos.down())`.
        if down_solid && !side_state.is_solid_block() {
            let down_pos = side_pos.down();
            let (down_block, down_state) = world.get_block_and_state(&down_pos);
            if down_block == &Block::REDSTONE_WIRE {
                f(down_pos, down_state.id);
            }
        }
    }
}

/// Computes the maximum incoming wire signal for `pos` from wires OUTSIDE `in_network`
/// (whose power is fixed during this pass), mirroring `get_incoming_wire_signal`.
#[inline]
fn boundary_incoming_wire_signal(
    world: &World,
    pos: BlockPos,
    in_network: &FxHashMap<BlockPos, u32>,
) -> u8 {
    let mut max_wire_signal = 0u8;
    let is_up_conductor = world.get_block_state(&pos.up()).is_solid_block();

    for direction in BlockDirection::horizontal() {
        let neighbor_pos = pos.offset(direction.to_offset());
        let (neighbor_block, neighbor_state) = world.get_block_and_state(&neighbor_pos);

        if neighbor_block == &Block::REDSTONE_WIRE && !in_network.contains_key(&neighbor_pos) {
            let wire = RedstoneWireLikeProperties::from_state_id(neighbor_state.id);
            max_wire_signal = max_wire_signal.max(wire.power);
        }

        if !is_up_conductor && neighbor_state.is_solid_block() {
            let neighbor_up_pos = neighbor_pos.up();
            if !in_network.contains_key(&neighbor_up_pos) {
                let (up_block, up_state) = world.get_block_and_state(&neighbor_up_pos);
                if up_block == &Block::REDSTONE_WIRE {
                    let wire = RedstoneWireLikeProperties::from_state_id(up_state.id);
                    max_wire_signal = max_wire_signal.max(wire.power);
                }
            }
        } else if !neighbor_state.is_solid_block() {
            let neighbor_down_pos = neighbor_pos.down();
            if !in_network.contains_key(&neighbor_down_pos) {
                let (down_block, down_state) = world.get_block_and_state(&neighbor_down_pos);
                if down_block == &Block::REDSTONE_WIRE {
                    let wire = RedstoneWireLikeProperties::from_state_id(down_state.id);
                    max_wire_signal = max_wire_signal.max(wire.power);
                }
            }
        }
    }

    max_wire_signal.saturating_sub(1)
}

/// Evaluates and updates the connected redstone wire network starting at `root_pos` using
/// Alternate Current's single-pass fixed-point power graph algorithm.
pub fn update_network(world: &Arc<World>, root_pos: &BlockPos) {
    pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::BlockRedstoneWireUpdate);

    let (block, state) = world.get_block_and_state(root_pos);
    if block != &Block::REDSTONE_WIRE {
        return;
    }

    let root_wire = RedstoneWireLikeProperties::from_state_id(state.id);
    let old_power = root_wire.power;
    let quick_target = calculate_target_strength(world, root_pos);
    if quick_target == old_power {
        return;
    }

    let mut pooled = PooledSolver(Some(PooledSolver::acquire()));
    let Some(solver) = pooled.0.as_mut() else {
        return;
    };

    if quick_target < old_power {
        solve_decrease(world, *root_pos, root_wire, old_power, solver);
    } else {
        solve_increase(world, *root_pos, root_wire, old_power, quick_target, solver);
    }

    // Collect changed wires before mutating the world.
    for (idx, node) in solver.nodes.iter().enumerate() {
        if node.new_power != node.old_power {
            solver.changed_indices.push(idx as u32);
        }
    }

    if solver.changed_indices.is_empty() {
        return;
    }

    let has_physics_listeners = world
        .server
        .upgrade()
        .is_some_and(|s| s.plugin_manager.has_handlers::<BlockPhysicsEvent>());

    // Phase 1: Write all new wire power states ONCE without triggering recursive wire shape/
    // neighbor cascades.
    for &idx in &solver.changed_indices {
        let node = &solver.nodes[idx as usize];
        let mut updated = node.wire;
        updated.power = node.new_power;
        let new_state_id = updated.to_state_id(&Block::REDSTONE_WIRE);

        world.set_block_state(
            &node.pos,
            new_state_id,
            BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
        );
    }

    // Phase 2: Collect observer shape updates (direct neighbors) and deduplicated neighbor update
    // targets (Manhattan distance <= 2 from any changed wire, matching vanilla's 7-origin x
    // 6-direction update footprint). Skip `REDSTONE_WIRE` (already solved by this pass) and inert
    // blocks with no BlockBehaviour when no plugin listens to BlockPhysicsEvent.
    for &idx in &solver.changed_indices {
        let center = solver.nodes[idx as usize].pos;

        // Direct neighbors of `center` (distance 1): check both observers and neighbor updates once.
        for dir in BlockDirection::update_order() {
            let n1 = center.offset(dir.to_offset());
            if solver.node_map.contains_key(&n1) {
                continue;
            }
            let block = world.get_block(&n1);
            if block == &Block::OBSERVER {
                solver.observer_updates.push((n1, dir.opposite()));
            }
            if solver.notify_seen.insert(n1)
                && (has_physics_listeners
                    || (block != &Block::REDSTONE_WIRE
                        && world.block_registry.get_pumpkin_block(block.id).is_some()))
            {
                solver.notify_targets.push(n1);
            }
        }

        // Distance 2 neighbors around each direct neighbor of `center`.
        for outer in BlockDirection::all() {
            let origin = center.offset(outer.to_offset());
            for dir in BlockDirection::update_order() {
                let n2 = origin.offset(dir.to_offset());
                if !solver.node_map.contains_key(&n2) && solver.notify_seen.insert(n2) {
                    if has_physics_listeners {
                        solver.notify_targets.push(n2);
                    } else {
                        let block = world.get_block(&n2);
                        if block != &Block::REDSTONE_WIRE
                            && world.block_registry.get_pumpkin_block(block.id).is_some()
                        {
                            solver.notify_targets.push(n2);
                        }
                    }
                }
            }
        }
    }

    // Phase 3: Emit observer shape updates and deduplicated neighbor updates.
    // Because `PooledSolver` uses a pool stack rather than a single active borrow, any nested
    // wire update triggered synchronously by a downstream block acquires its own solver cleanly.
    for &(obs_pos, dir) in &solver.observer_updates {
        world.replace_with_state_for_neighbor_update(&obs_pos, dir, BlockFlags::NOTIFY_LISTENERS);
    }

    for &target in &solver.notify_targets {
        world.update_neighbor(&target, &Block::REDSTONE_WIRE);
    }
}

/// Handles a power increase at `root_pos`: expands strictly while `next_power > neighbor.power`
/// via 15-level Dial's buckets. Visits each strengthened wire once.
fn solve_increase(
    world: &World,
    root_pos: BlockPos,
    root_wire: RedstoneWireProperties,
    old_power: u8,
    root_target: u8,
    solver: &mut WireSolver,
) {
    let root_idx = solver.push_node(root_pos, root_wire, old_power, root_target);
    if root_target > 1 {
        solver.buckets[usize::from(root_target)].push(root_idx);
    }

    for level in (2..=SIGNAL_MAX).rev() {
        let next_power = (level - 1) as u8;
        while let Some(u_idx) = solver.buckets[level].pop() {
            let u_node = &solver.nodes[u_idx as usize];
            if usize::from(u_node.new_power) != level {
                continue;
            }
            let u_pos = u_node.pos;

            for_each_outgoing_wire(world, u_pos, |v_pos, v_state_id| {
                if let Some(&v_idx) = solver.node_map.get(&v_pos) {
                    let v_node = &mut solver.nodes[v_idx as usize];
                    if next_power > v_node.new_power {
                        v_node.new_power = next_power;
                        if next_power > 1 {
                            solver.buckets[usize::from(next_power)].push(v_idx);
                        }
                    }
                } else {
                    let v_wire = RedstoneWireLikeProperties::from_state_id(v_state_id);
                    if next_power > v_wire.power {
                        let v_idx = solver.push_node(v_pos, v_wire, v_wire.power, next_power);
                        if next_power > 1 {
                            solver.buckets[usize::from(next_power)].push(v_idx);
                        }
                    }
                }
            });
        }
    }
}

/// Handles a power decrease at `root_pos`:
/// 1. Decrease-BFS collects every wire reachable from `root_pos` along strictly decreasing
///    `0 < v.old_power < u.old_power` directed edges, caching intra-component edges.
/// 2. Seeds each collected wire with its external non-wire signal and any fixed boundary wire
///    signals (wires outside the decrease set).
/// 3. Propagates surviving power through the component via 15-level Dial's buckets.
fn solve_decrease(
    world: &World,
    root_pos: BlockPos,
    root_wire: RedstoneWireProperties,
    old_power: u8,
    solver: &mut WireSolver,
) {
    let root_idx = solver.push_node(root_pos, root_wire, old_power, 0);
    solver.bfs_queue.push(root_idx);

    let mut q_head = 0usize;
    while q_head < solver.bfs_queue.len() {
        let u_idx = solver.bfs_queue[q_head];
        q_head += 1;
        let u_pos = solver.nodes[u_idx as usize].pos;
        let u_old = solver.nodes[u_idx as usize].old_power;

        let edge_start = solver.edges.len() as u32;
        for_each_outgoing_wire(world, u_pos, |v_pos, v_state_id| {
            if let Some(&v_idx) = solver.node_map.get(&v_pos) {
                solver.edges.push(v_idx);
            } else {
                let v_wire = RedstoneWireLikeProperties::from_state_id(v_state_id);
                if v_wire.power > 0 && v_wire.power < u_old {
                    let v_idx = solver.push_node(v_pos, v_wire, v_wire.power, 0);
                    solver.edges.push(v_idx);
                    solver.bfs_queue.push(v_idx);
                }
            }
        });
        let edge_len = (solver.edges.len() as u32 - edge_start) as u8;
        let u_node = &mut solver.nodes[u_idx as usize];
        u_node.edge_start = edge_start;
        u_node.edge_len = edge_len;
    }

    // Seed external (non-wire) and boundary-wire power for every node in the decrease component.
    for idx in 0..solver.nodes.len() {
        let pos = solver.nodes[idx].pos;
        let mut ext = get_block_signal(world, &pos);
        if ext < SIGNAL_MAX as u8 {
            ext = ext.max(boundary_incoming_wire_signal(world, pos, &solver.node_map));
        }
        if ext > 0 {
            solver.nodes[idx].new_power = ext;
            if ext > 1 {
                solver.buckets[usize::from(ext)].push(idx as u32);
            }
        }
    }

    // Propagate surviving power across cached edges in strictly decreasing signal order.
    for level in (2..=SIGNAL_MAX).rev() {
        let next_power = (level - 1) as u8;
        while let Some(u_idx) = solver.buckets[level].pop() {
            let (u_pos, u_old, u_new, edge_start, edge_len) = {
                let u = &solver.nodes[u_idx as usize];
                (
                    u.pos,
                    u.old_power,
                    u.new_power,
                    u.edge_start as usize,
                    usize::from(u.edge_len),
                )
            };
            if usize::from(u_new) != level {
                continue;
            }

            for e in edge_start..edge_start + edge_len {
                let v_idx = solver.edges[e];
                let v = &mut solver.nodes[v_idx as usize];
                if next_power > v.new_power {
                    v.new_power = next_power;
                    if next_power > 1 {
                        solver.buckets[usize::from(next_power)].push(v_idx);
                    }
                }
            }

            // Rare simultaneous turn-on + turn-off: if a node in the decrease component ended up
            // stronger than before, also spill into wires outside the decrease set.
            if u_new > u_old {
                for_each_outgoing_wire(world, u_pos, |v_pos, v_state_id| {
                    if !solver.node_map.contains_key(&v_pos) {
                        let v_wire = RedstoneWireLikeProperties::from_state_id(v_state_id);
                        if next_power > v_wire.power {
                            let v_idx = solver.push_node(v_pos, v_wire, v_wire.power, next_power);
                            if next_power > 1 {
                                solver.buckets[usize::from(next_power)].push(v_idx);
                            }
                        }
                    }
                });
            }
        }
    }
}
