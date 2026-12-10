use std::cell::RefCell;
use std::sync::{Arc, MutexGuard, OnceLock, RwLockReadGuard};

use crossbeam::queue::SegQueue;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::{BlockDirection, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;

use crate::chunk::io::Dirtiable;
use crate::chunk::palette::BlockPalette;
use crate::chunk::{ChunkData, ChunkHeightmapType, ChunkLight};
use crate::level::Level;
use crate::lighting::props::{
    META_BLOCKS_SKY, light_meta_table, light_props_table, lookup_props, unpack_block_opacity,
    unpack_eff_opacity, unpack_luminance,
};

const WINDOW_RADIUS: i32 = 2;
const WINDOW_DIM: usize = 5; // 5x5 chunks = +/-32..47 blocks around origin
const WINDOW_SLOTS: usize = WINDOW_DIM * WINDOW_DIM;

const DIR_WEST: u8 = 0; // -x
const DIR_EAST: u8 = 1; // +x
const DIR_NORTH: u8 = 2; // -z
const DIR_SOUTH: u8 = 3; // +z
const DIR_DOWN: u8 = 4; // -y
const DIR_UP: u8 = 5; // +y
const DIR_NONE: u8 = 7;

const DIRS: [(u8, i32, i32, i32); 6] = [
    (DIR_WEST, -1, 0, 0),
    (DIR_EAST, 1, 0, 0),
    (DIR_NORTH, 0, 0, -1),
    (DIR_SOUTH, 0, 0, 1),
    (DIR_DOWN, 0, -1, 0),
    (DIR_UP, 0, 1, 0),
];

/// Packed 64-bit queue entry: `(dx: i16, dz: i16, y: i16, level: u8, skip_dir: u8)`.
#[inline]
const fn pack_node(dx: i32, y: i32, dz: i32, level: u8, skip_dir: u8) -> u64 {
    let dx_bits = (dx as i16 as u16) as u64;
    let dz_bits = (dz as i16 as u16) as u64;
    let y_bits = (y as i16 as u16) as u64;
    dx_bits | (dz_bits << 16) | (y_bits << 32) | ((level as u64) << 48) | ((skip_dir as u64) << 56)
}

#[inline]
const fn unpack_node(packed: u64) -> (i32, i32, i32, u8, u8) {
    let dx = (packed as u16 as i16) as i32;
    let dz = ((packed >> 16) as u16 as i16) as i32;
    let y = ((packed >> 32) as u16 as i16) as i32;
    let level = ((packed >> 48) & 0xFF) as u8;
    let skip_dir = ((packed >> 56) & 0xFF) as u8;
    (dx, y, dz, level, skip_dir)
}

/// Reusable flat FIFO ring buffer of packed `u64` lighting nodes (zero per-update allocs).
#[derive(Default)]
struct FlatNodeQueue {
    buf: Vec<u64>,
    head: usize,
}

impl FlatNodeQueue {
    #[inline]
    fn clear(&mut self) {
        self.buf.clear();
        self.head = 0;
    }

    #[inline]
    fn push(&mut self, node: u64) {
        self.buf.push(node);
    }

    #[inline]
    fn pop(&mut self) -> Option<u64> {
        (self.head < self.buf.len()).then(|| {
            let v = self.buf[self.head];
            self.head += 1;
            if self.head == self.buf.len() {
                self.buf.clear();
                self.head = 0;
            }
            v
        })
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.head >= self.buf.len()
    }
}

#[derive(Default)]
struct RuntimeScratch {
    dec: FlatNodeQueue,
    inc: FlatNodeQueue,
}

thread_local! {
    static RUNTIME_SCRATCH: RefCell<RuntimeScratch> = RefCell::new(RuntimeScratch::default());
}

/// Immutable 5x5 chunk-pointer window lazily populated via `OnceLock` so a separate
/// `LightGuardCache<'w>` can hold active chunk read/light locks across consecutive BFS nodes
/// with zero `DashMap` lookups and zero unsafe code.
struct ChunkWindow<'a> {
    level: &'a Level,
    origin_cx: i32,
    origin_cz: i32,
    slots: [OnceLock<Option<Arc<ChunkData>>>; WINDOW_SLOTS],
}

impl<'a> ChunkWindow<'a> {
    fn new(level: &'a Level, origin_cx: i32, origin_cz: i32) -> Self {
        Self {
            level,
            origin_cx,
            origin_cz,
            slots: std::array::from_fn(|_| OnceLock::new()),
        }
    }

    #[inline]
    fn slot_index(&self, cx: i32, cz: i32) -> Option<usize> {
        let rx = cx - self.origin_cx + WINDOW_RADIUS;
        let rz = cz - self.origin_cz + WINDOW_RADIUS;
        ((0..WINDOW_DIM as i32).contains(&rx) && (0..WINDOW_DIM as i32).contains(&rz))
            .then(|| (rx as usize) * WINDOW_DIM + (rz as usize))
    }

    #[inline]
    fn get_slot(&self, slot: usize) -> Option<&Arc<ChunkData>> {
        self.slots[slot]
            .get_or_init(|| {
                let rx = (slot / WINDOW_DIM) as i32 - WINDOW_RADIUS;
                let rz = (slot % WINDOW_DIM) as i32 - WINDOW_RADIUS;
                let coords = Vector2::new(self.origin_cx + rx, self.origin_cz + rz);
                self.level.read_chunk_sync(&coords, Arc::clone)
            })
            .as_ref()
    }
}

/// Holds at most one active chunk's `block_sections` read guard and `light_engine` mutex guard
/// at a time (strict lock order: always release old chunk guards before acquiring new chunk;
/// always acquire `block_sections` before `light_engine` on the same chunk).
struct LightGuardCache<'w, 'a> {
    window: &'w ChunkWindow<'a>,
    active_slot: usize,
    active_blocks: Option<RwLockReadGuard<'w, Box<[BlockPalette]>>>,
    active_light: Option<MutexGuard<'w, ChunkLight>>,
    active_min_y: i32,
    dirty_mask: u32,
}

impl<'w, 'a> LightGuardCache<'w, 'a> {
    const fn new(window: &'w ChunkWindow<'a>) -> Self {
        Self {
            window,
            active_slot: usize::MAX,
            active_blocks: None,
            active_light: None,
            active_min_y: 0,
            dirty_mask: 0,
        }
    }

    #[inline]
    fn release_active(&mut self) {
        self.active_light = None;
        self.active_blocks = None;
        self.active_slot = usize::MAX;
    }

    #[inline]
    fn bind_slot(&mut self, slot: usize) -> bool {
        if self.active_slot == slot {
            return true;
        }
        // Release previous chunk's locks first so we never lock two chunks simultaneously.
        self.release_active();
        let Some(chunk) = self.window.get_slot(slot) else {
            return false;
        };
        let blocks = chunk
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.active_min_y = chunk.section.min_y;
        self.active_blocks = Some(blocks);
        self.active_light = Some(light);
        self.active_slot = slot;
        true
    }

    #[inline]
    fn get_block_and_light(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        is_sky: bool,
    ) -> Option<(BlockStateId, u8)> {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;

        if let Some(slot) = self.window.slot_index(cx, cz) {
            if !self.bind_slot(slot) {
                return None;
            }
            let rel_y = y - self.active_min_y;
            if rel_y < 0 {
                return None;
            }
            let sec = (rel_y as usize) >> 4;
            let ly = (rel_y as usize) & 15;
            let block_id = self
                .active_blocks
                .as_ref()
                .and_then(|secs| secs.get(sec))
                .map_or(BlockStateId::AIR, |p| p.get(lx, ly, lz));
            let light = self.active_light.as_ref().and_then(|l| {
                let arr = if is_sky { &l.sky_light } else { &l.block_light };
                arr.get(sec).map(|c| c.get(lx, ly, lz))
            })?;
            return Some((block_id, light));
        }

        // Rare fallback outside the 5x5 window.
        self.release_active();
        let coords = Vector2::new(cx, cz);
        self.window
            .level
            .read_chunk_sync(&coords, |chunk| {
                let rel_y = y - chunk.section.min_y;
                if rel_y < 0 {
                    return None;
                }
                let sec = (rel_y as usize) >> 4;
                let ly = (rel_y as usize) & 15;
                let block_id = chunk
                    .section
                    .get_block_absolute_y(lx, y, lz)
                    .unwrap_or(BlockStateId::AIR);
                let l = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let arr = if is_sky { &l.sky_light } else { &l.block_light };
                let light = arr.get(sec)?.get(lx, ly, lz);
                Some((block_id, light))
            })
            .flatten()
    }

    #[inline]
    fn get_light(&mut self, x: i32, y: i32, z: i32, is_sky: bool) -> Option<u8> {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;

        if let Some(slot) = self.window.slot_index(cx, cz) {
            if !self.bind_slot(slot) {
                return None;
            }
            let rel_y = y - self.active_min_y;
            if rel_y < 0 {
                return None;
            }
            let sec = (rel_y as usize) >> 4;
            let ly = (rel_y as usize) & 15;
            return self.active_light.as_ref().and_then(|l| {
                let arr = if is_sky { &l.sky_light } else { &l.block_light };
                arr.get(sec).map(|c| c.get(lx, ly, lz))
            });
        }

        self.release_active();
        let coords = Vector2::new(cx, cz);
        self.window
            .level
            .read_chunk_sync(&coords, |chunk| {
                let rel_y = y - chunk.section.min_y;
                if rel_y < 0 {
                    return None;
                }
                let sec = (rel_y as usize) >> 4;
                let ly = (rel_y as usize) & 15;
                let l = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let arr = if is_sky { &l.sky_light } else { &l.block_light };
                Some(arr.get(sec)?.get(lx, ly, lz))
            })
            .flatten()
    }

    #[inline]
    fn set_light(&mut self, x: i32, y: i32, z: i32, is_sky: bool, level: u8) -> bool {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;

        if let Some(slot) = self.window.slot_index(cx, cz) {
            if !self.bind_slot(slot) {
                return false;
            }
            let rel_y = y - self.active_min_y;
            if rel_y < 0 {
                return false;
            }
            let sec = (rel_y as usize) >> 4;
            let ly = (rel_y as usize) & 15;
            if let Some(l) = self.active_light.as_mut() {
                let arr = if is_sky {
                    &mut l.sky_light
                } else {
                    &mut l.block_light
                };
                if let Some(container) = arr.get_mut(sec) {
                    container.set(lx, ly, lz, level);
                    self.dirty_mask |= 1u32 << slot;
                    return true;
                }
            }
            return false;
        }

        self.release_active();
        let coords = Vector2::new(cx, cz);
        self.window
            .level
            .read_chunk_sync(&coords, |chunk| {
                let rel_y = y - chunk.section.min_y;
                if rel_y < 0 {
                    return false;
                }
                let sec = (rel_y as usize) >> 4;
                let ly = (rel_y as usize) & 15;
                let written = {
                    let mut l = chunk
                        .light_engine
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let arr = if is_sky {
                        &mut l.sky_light
                    } else {
                        &mut l.block_light
                    };
                    arr.get_mut(sec).is_some_and(|container| {
                        container.set(lx, ly, lz, level);
                        true
                    })
                };
                if written && !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
                written
            })
            .unwrap_or(false)
    }

    /// O(1) heightmap-backed open-sky check, falling back to single-lock homogeneous-skipping
    /// section scan only for the `(pos.y + 1)..=world_surface` range.
    fn has_open_sky_above(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        max_y: i32,
        props_lut: &[u8; 65_536],
    ) -> bool {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::LightRuntimeSkyScan);
        pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::LightRuntimeSkyScans);

        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;
        let top_limit = max_y - 1;
        if y >= top_limit {
            return true;
        }

        let Some(slot) = self.window.slot_index(cx, cz) else {
            return true;
        };
        let Some(chunk) = self.window.get_slot(slot) else {
            return true;
        };

        // 1. O(1) WorldSurface heightmap fast path.
        let min_y = chunk.section.min_y;
        let scan_top = {
            let hm = chunk
                .heightmap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if hm.world_surface.is_some() {
                let surface_y = hm.get(ChunkHeightmapType::WorldSurface, x, z, min_y);
                if y >= surface_y {
                    return true;
                }
                surface_y.min(top_limit)
            } else {
                top_limit
            }
        };

        // 2. Single-lock section scan skipping Homogeneous transparent sections in O(1).
        if !self.bind_slot(slot) {
            return true;
        }
        let Some(sections) = self.active_blocks.as_ref() else {
            return true;
        };

        let mut cur_y = y + 1;
        while cur_y <= scan_top {
            let rel_y = cur_y - min_y;
            if rel_y < 0 {
                cur_y = min_y;
                continue;
            }
            let sec_idx = (rel_y as usize) >> 4;
            let Some(palette) = sections.get(sec_idx) else {
                return true;
            };
            let sec_end_y = (min_y + ((sec_idx + 1) as i32) * 16 - 1).min(scan_top);
            if let Some(homo_id) = palette.homogeneous() {
                if homo_id != BlockStateId::AIR
                    && unpack_eff_opacity(lookup_props(props_lut, homo_id)) > 0
                {
                    return false;
                }
                cur_y = sec_end_y + 1;
                continue;
            }
            for sy in cur_y..=sec_end_y {
                let id = palette.get(lx, ((sy - min_y) as usize) & 15, lz);
                if id != BlockStateId::AIR && unpack_eff_opacity(lookup_props(props_lut, id)) > 0 {
                    return false;
                }
            }
            cur_y = sec_end_y + 1;
        }
        true
    }
}

impl Drop for LightGuardCache<'_, '_> {
    fn drop(&mut self) {
        self.release_active();
        let mut mask = self.dirty_mask;
        while mask != 0 {
            let slot = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(chunk) = self.window.get_slot(slot)
                && !chunk.is_dirty()
            {
                chunk.mark_dirty(true);
            }
        }
    }
}

pub struct DynamicLightEngine {
    min_y: i32,
    max_y: i32,
    block_decrease: SegQueue<(BlockPos, u8)>,
    block_increase: SegQueue<(BlockPos, u8)>,
    sky_decrease: SegQueue<(BlockPos, u8)>,
    sky_increase: SegQueue<(BlockPos, u8)>,
}

impl DynamicLightEngine {
    #[must_use]
    pub const fn new(min_y: i32, max_y: i32) -> Self {
        Self {
            min_y,
            max_y,
            block_decrease: SegQueue::new(),
            block_increase: SegQueue::new(),
            sky_decrease: SegQueue::new(),
            sky_increase: SegQueue::new(),
        }
    }

    /// Handles all lighting updates triggered by a block change (placement/break) using
    /// a flat 5x5 chunk-pointer window, single-chunk cached locks, 1-byte LUT lookups,
    /// O(1) heightmap sky checks, and TLS packed `u64` queues.
    pub fn update_lighting_at(&self, level: &Arc<Level>, pos: BlockPos) {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::LightRuntimeUpdate);
        pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::LightRuntimeUpdates);

        let origin_x = pos.0.x;
        let origin_z = pos.0.z;
        let window = ChunkWindow::new(level, origin_x >> 4, origin_z >> 4);
        let mut guards = LightGuardCache::new(&window);

        RUNTIME_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            // Block Light
            {
                pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::LightRuntimeBlockBfs);
                self.check_and_run_block_light(level, pos, &mut guards, &mut scratch);
            };
            // Sky Light
            {
                pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::LightRuntimeSkyBfs);
                self.check_and_run_sky_light(level, pos, &mut guards, &mut scratch);
            };
        });
    }

    fn check_and_run_block_light(
        &self,
        level: &Level,
        pos: BlockPos,
        guards: &mut LightGuardCache<'_, '_>,
        scratch: &mut RuntimeScratch,
    ) {
        match level.lighting_config {
            LightingEngineConfig::Full => {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, false, 15);
                return;
            }
            LightingEngineConfig::Dark => {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, false, 0);
                return;
            }
            LightingEngineConfig::Default => {}
        }

        let origin_x = pos.0.x;
        let origin_z = pos.0.z;
        let props_lut = light_props_table();

        scratch.dec.clear();
        scratch.inc.clear();

        // Drain any externally queued entries first.
        while let Some((p, lvl)) = self.block_decrease.pop() {
            scratch.dec.push(pack_node(
                p.0.x - origin_x,
                p.0.y,
                p.0.z - origin_z,
                lvl,
                DIR_NONE,
            ));
        }
        while let Some((p, lvl)) = self.block_increase.pop() {
            scratch.inc.push(pack_node(
                p.0.x - origin_x,
                p.0.y,
                p.0.z - origin_z,
                lvl,
                DIR_NONE,
            ));
        }

        if let Some((block_id, current_light)) =
            guards.get_block_and_light(pos.0.x, pos.0.y, pos.0.z, false)
        {
            let expected_light = unpack_luminance(lookup_props(props_lut, block_id));

            if expected_light < current_light {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, false, expected_light);
                scratch
                    .dec
                    .push(pack_node(0, pos.0.y, 0, current_light, DIR_NONE));
            } else if expected_light > current_light {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, false, expected_light);
                scratch
                    .inc
                    .push(pack_node(0, pos.0.y, 0, expected_light, DIR_NONE));
            }

            if expected_light >= current_light {
                for &(_, ddx, ddy, ddz) in &DIRS {
                    let ny = pos.0.y + ddy;
                    if ny < self.min_y || ny >= self.max_y {
                        continue;
                    }
                    let nx = pos.0.x + ddx;
                    let nz = pos.0.z + ddz;
                    if let Some(n_light) = guards.get_light(nx, ny, nz, false)
                        && n_light > expected_light + 1
                    {
                        scratch.inc.push(pack_node(ddx, ny, ddz, n_light, DIR_NONE));
                    }
                }
            }
        }

        self.run_block_bfs(origin_x, origin_z, guards, scratch, props_lut);
    }

    fn run_block_bfs(
        &self,
        origin_x: i32,
        origin_z: i32,
        guards: &mut LightGuardCache<'_, '_>,
        scratch: &mut RuntimeScratch,
        props_lut: &[u8; 65_536],
    ) -> i32 {
        let mut updates = 0;
        loop {
            let mut round = 0;

            while let Some(node) = scratch.dec.pop() {
                round += 1;
                let (dx, y, dz, removed_light, skip_dir) = unpack_node(node);
                let x = origin_x + dx;
                let z = origin_z + dz;

                let current_level = guards.get_light(x, y, z, false).unwrap_or(0);
                if current_level != 0 || removed_light == 0 {
                    continue;
                }

                for &(dir, ddx, ddy, ddz) in &DIRS {
                    if dir == skip_dir {
                        continue;
                    }
                    let ny = y + ddy;
                    if ny < self.min_y || ny >= self.max_y {
                        continue;
                    }
                    let nx = x + ddx;
                    let nz = z + ddz;
                    let Some((n_id, n_light)) = guards.get_block_and_light(nx, ny, nz, false)
                    else {
                        continue;
                    };
                    if n_light == 0 {
                        continue;
                    }
                    let packed = lookup_props(props_lut, n_id);
                    let opacity = unpack_block_opacity(packed);
                    let expected = removed_light.saturating_sub(opacity);

                    if n_light <= expected {
                        let n_lum = unpack_luminance(packed);
                        if n_lum == 0 {
                            guards.set_light(nx, ny, nz, false, 0);
                            scratch
                                .dec
                                .push(pack_node(dx + ddx, ny, dz + ddz, n_light, dir ^ 1));
                        } else {
                            guards.set_light(nx, ny, nz, false, n_lum);
                            scratch
                                .inc
                                .push(pack_node(dx + ddx, ny, dz + ddz, n_lum, DIR_NONE));
                        }
                    } else {
                        scratch
                            .inc
                            .push(pack_node(dx + ddx, ny, dz + ddz, n_light, DIR_NONE));
                    }
                }
            }

            while let Some(node) = scratch.inc.pop() {
                round += 1;
                let (dx, y, dz, queued_light, skip_dir) = unpack_node(node);
                let x = origin_x + dx;
                let z = origin_z + dz;
                let light_level = guards.get_light(x, y, z, false).unwrap_or(0);
                if light_level <= 1 || light_level < queued_light {
                    continue;
                }

                for &(dir, ddx, ddy, ddz) in &DIRS {
                    if dir == skip_dir {
                        continue;
                    }
                    let ny = y + ddy;
                    if ny < self.min_y || ny >= self.max_y {
                        continue;
                    }
                    let nx = x + ddx;
                    let nz = z + ddz;
                    let Some((n_id, n_light)) = guards.get_block_and_light(nx, ny, nz, false)
                    else {
                        continue;
                    };
                    if n_light >= light_level - 1 {
                        continue;
                    }
                    let opacity = unpack_block_opacity(lookup_props(props_lut, n_id));
                    let new_light = light_level.saturating_sub(opacity);
                    if new_light > n_light
                        && guards.set_light(nx, ny, nz, false, new_light)
                        && new_light > 1
                    {
                        scratch
                            .inc
                            .push(pack_node(dx + ddx, ny, dz + ddz, new_light, dir ^ 1));
                    }
                }
            }

            updates += round;
            if round == 0 || (scratch.dec.is_empty() && scratch.inc.is_empty()) {
                break;
            }
        }
        updates
    }

    fn check_and_run_sky_light(
        &self,
        level: &Level,
        pos: BlockPos,
        guards: &mut LightGuardCache<'_, '_>,
        scratch: &mut RuntimeScratch,
    ) {
        match level.lighting_config {
            LightingEngineConfig::Full => {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, true, 15);
                return;
            }
            LightingEngineConfig::Dark => {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, true, 0);
                return;
            }
            LightingEngineConfig::Default => {}
        }

        if !level.world_gen.load().dimension().has_skylight {
            return;
        }

        let origin_x = pos.0.x;
        let origin_z = pos.0.z;
        let props_lut = light_props_table();
        let meta_lut = light_meta_table();

        scratch.dec.clear();
        scratch.inc.clear();

        while let Some((p, lvl)) = self.sky_decrease.pop() {
            scratch.dec.push(pack_node(
                p.0.x - origin_x,
                p.0.y,
                p.0.z - origin_z,
                lvl,
                DIR_NONE,
            ));
        }
        while let Some((p, lvl)) = self.sky_increase.pop() {
            scratch.inc.push(pack_node(
                p.0.x - origin_x,
                p.0.y,
                p.0.z - origin_z,
                lvl,
                DIR_NONE,
            ));
        }

        if let Some((block_id, current_light)) =
            guards.get_block_and_light(pos.0.x, pos.0.y, pos.0.z, true)
        {
            let eff_opacity = unpack_eff_opacity(lookup_props(props_lut, block_id));
            let blocks_sky = (lookup_props(meta_lut, block_id) & META_BLOCKS_SKY) != 0;

            let expected_light = if blocks_sky {
                0
            } else if guards.has_open_sky_above(pos.0.x, pos.0.y, pos.0.z, self.max_y, props_lut) {
                15u8.saturating_sub(eff_opacity)
            } else {
                let mut best_light = 0u8;
                for &(dir, ddx, ddy, ddz) in &DIRS {
                    let ny = pos.0.y + ddy;
                    if ny < self.min_y || ny >= self.max_y {
                        continue;
                    }
                    let n_light = guards
                        .get_light(pos.0.x + ddx, ny, pos.0.z + ddz, true)
                        .unwrap_or(0);
                    let potential = if n_light == 15 && dir == DIR_UP && eff_opacity == 0 {
                        15
                    } else {
                        n_light.saturating_sub(1)
                    };
                    best_light = best_light.max(potential);
                }
                best_light.saturating_sub(eff_opacity)
            };

            if expected_light < current_light {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, true, expected_light);
                scratch
                    .dec
                    .push(pack_node(0, pos.0.y, 0, current_light, DIR_NONE));
            } else if expected_light > current_light {
                guards.set_light(pos.0.x, pos.0.y, pos.0.z, true, expected_light);
                scratch
                    .inc
                    .push(pack_node(0, pos.0.y, 0, expected_light, DIR_NONE));
            }

            if expected_light >= current_light && expected_light > 0 {
                scratch
                    .inc
                    .push(pack_node(0, pos.0.y, 0, expected_light, DIR_NONE));
            }
        }

        self.run_sky_bfs(origin_x, origin_z, guards, scratch, props_lut);
    }

    fn run_sky_bfs(
        &self,
        origin_x: i32,
        origin_z: i32,
        guards: &mut LightGuardCache<'_, '_>,
        scratch: &mut RuntimeScratch,
        props_lut: &[u8; 65_536],
    ) -> i32 {
        let mut updates = 0;
        loop {
            let mut round = 0;

            while let Some(node) = scratch.dec.pop() {
                round += 1;
                let (dx, y, dz, removed_light, skip_dir) = unpack_node(node);
                let x = origin_x + dx;
                let z = origin_z + dz;

                for &(dir, ddx, ddy, ddz) in &DIRS {
                    if dir == skip_dir {
                        continue;
                    }
                    let ny = y + ddy;
                    if ny < self.min_y || ny >= self.max_y {
                        continue;
                    }
                    let nx = x + ddx;
                    let nz = z + ddz;
                    let Some((n_id, n_light)) = guards.get_block_and_light(nx, ny, nz, true) else {
                        continue;
                    };
                    if n_light == 0 {
                        continue;
                    }
                    let eff_op = unpack_eff_opacity(lookup_props(props_lut, n_id));
                    let expected = if removed_light == 15 && dir == DIR_DOWN && eff_op == 0 {
                        15
                    } else {
                        removed_light.saturating_sub(1).saturating_sub(eff_op)
                    };

                    if n_light == expected || n_light < removed_light {
                        guards.set_light(nx, ny, nz, true, 0);
                        scratch
                            .dec
                            .push(pack_node(dx + ddx, ny, dz + ddz, n_light, dir ^ 1));
                    } else if n_light >= removed_light {
                        scratch
                            .inc
                            .push(pack_node(dx + ddx, ny, dz + ddz, n_light, DIR_NONE));
                    }
                }
            }

            while let Some(node) = scratch.inc.pop() {
                round += 1;
                let (dx, y, dz, queued_light, skip_dir) = unpack_node(node);
                let x = origin_x + dx;
                let z = origin_z + dz;
                let light_level = guards.get_light(x, y, z, true).unwrap_or(0);
                if light_level == 0 || light_level < queued_light {
                    continue;
                }

                for &(dir, ddx, ddy, ddz) in &DIRS {
                    if dir == skip_dir {
                        continue;
                    }
                    let ny = y + ddy;
                    if ny < self.min_y || ny >= self.max_y {
                        continue;
                    }
                    let nx = x + ddx;
                    let nz = z + ddz;
                    let max_possible = if light_level == 15 && dir == DIR_DOWN {
                        15
                    } else {
                        light_level.saturating_sub(1)
                    };
                    let Some((n_id, n_light)) = guards.get_block_and_light(nx, ny, nz, true) else {
                        continue;
                    };
                    if n_light >= max_possible {
                        continue;
                    }
                    let eff_op = unpack_eff_opacity(lookup_props(props_lut, n_id));
                    let new_light = if light_level == 15 && dir == DIR_DOWN && eff_op == 0 {
                        15
                    } else {
                        light_level.saturating_sub(1).saturating_sub(eff_op)
                    };
                    if new_light > n_light {
                        guards.set_light(nx, ny, nz, true, new_light);
                        if new_light > 0 {
                            scratch
                                .inc
                                .push(pack_node(dx + ddx, ny, dz + ddz, new_light, dir ^ 1));
                        }
                    }
                }
            }

            updates += round;
            if round == 0 || (scratch.dec.is_empty() && scratch.inc.is_empty()) {
                break;
            }
        }
        updates
    }

    pub fn queue_block_light_decrease(&self, pos: BlockPos, level: u8) {
        self.block_decrease.push((pos, level));
    }

    pub fn queue_block_light_increase(&self, pos: BlockPos, level: u8) {
        self.block_increase.push((pos, level));
    }

    pub fn queue_sky_light_decrease(&self, pos: BlockPos, level: u8) {
        self.sky_decrease.push((pos, level));
    }

    pub fn queue_sky_light_increase(&self, pos: BlockPos, level: u8) {
        self.sky_increase.push((pos, level));
    }

    pub fn perform_block_light_updates(&self, level: &Arc<Level>) -> i32 {
        let first_dec = self.block_decrease.pop();
        let first_inc = if first_dec.is_none() {
            self.block_increase.pop()
        } else {
            None
        };
        let Some((origin, _)) = first_dec.or(first_inc) else {
            return 0;
        };

        let origin_x = origin.0.x;
        let origin_z = origin.0.z;
        let window = ChunkWindow::new(level, origin_x >> 4, origin_z >> 4);
        let mut guards = LightGuardCache::new(&window);
        let props_lut = light_props_table();

        RUNTIME_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.dec.clear();
            scratch.inc.clear();
            if let Some((p, lvl)) = first_dec {
                scratch.dec.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            if let Some((p, lvl)) = first_inc {
                scratch.inc.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            while let Some((p, lvl)) = self.block_decrease.pop() {
                scratch.dec.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            while let Some((p, lvl)) = self.block_increase.pop() {
                scratch.inc.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            self.run_block_bfs(origin_x, origin_z, &mut guards, &mut scratch, props_lut)
        })
    }

    pub fn check_block_light_updates(&self, level: &Arc<Level>, pos: BlockPos) {
        match level.lighting_config {
            LightingEngineConfig::Full => {
                self.set_block_light_level(level, &pos, 15).ok();
                return;
            }
            LightingEngineConfig::Dark => {
                self.set_block_light_level(level, &pos, 0).ok();
                return;
            }
            LightingEngineConfig::Default => {}
        }

        let current_light = self.get_block_light_level(level, &pos).unwrap_or(0);
        let expected_light = unpack_luminance(lookup_props(
            light_props_table(),
            level.get_block_state(&pos),
        ));

        if expected_light < current_light {
            self.set_block_light_level(level, &pos, expected_light).ok();
            self.queue_block_light_decrease(pos, current_light);
        } else if expected_light > current_light {
            self.set_block_light_level(level, &pos, expected_light).ok();
            self.queue_block_light_increase(pos, expected_light);
        }

        if expected_light >= current_light {
            self.check_neighbors_light_updates(level, pos, expected_light);
        }
    }

    pub fn check_neighbors_light_updates(
        &self,
        level: &Arc<Level>,
        pos: BlockPos,
        current_light: u8,
    ) {
        for dir in BlockDirection::all() {
            let neighbor_pos = pos.offset(dir.to_offset());

            if neighbor_pos.0.y < self.min_y || neighbor_pos.0.y >= self.max_y {
                continue;
            }
            if let Some(neighbor_light) = self.get_block_light_level(level, &neighbor_pos)
                && neighbor_light > current_light + 1
            {
                self.queue_block_light_increase(neighbor_pos, neighbor_light);
            }
        }
    }

    pub fn perform_sky_light_updates(&self, level: &Arc<Level>) -> i32 {
        let first_dec = self.sky_decrease.pop();
        let first_inc = if first_dec.is_none() {
            self.sky_increase.pop()
        } else {
            None
        };
        let Some((origin, _)) = first_dec.or(first_inc) else {
            return 0;
        };

        let origin_x = origin.0.x;
        let origin_z = origin.0.z;
        let window = ChunkWindow::new(level, origin_x >> 4, origin_z >> 4);
        let mut guards = LightGuardCache::new(&window);
        let props_lut = light_props_table();

        RUNTIME_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.dec.clear();
            scratch.inc.clear();
            if let Some((p, lvl)) = first_dec {
                scratch.dec.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            if let Some((p, lvl)) = first_inc {
                scratch.inc.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            while let Some((p, lvl)) = self.sky_decrease.pop() {
                scratch.dec.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            while let Some((p, lvl)) = self.sky_increase.pop() {
                scratch.inc.push(pack_node(
                    p.0.x - origin_x,
                    p.0.y,
                    p.0.z - origin_z,
                    lvl,
                    DIR_NONE,
                ));
            }
            self.run_sky_bfs(origin_x, origin_z, &mut guards, &mut scratch, props_lut)
        })
    }

    pub fn check_sky_light_updates(&self, level: &Arc<Level>, pos: BlockPos) {
        match level.lighting_config {
            LightingEngineConfig::Full => {
                self.set_sky_light_level(level, &pos, 15).ok();
                return;
            }
            LightingEngineConfig::Dark => {
                self.set_sky_light_level(level, &pos, 0).ok();
                return;
            }
            LightingEngineConfig::Default => {}
        }

        if !level.world_gen.load().dimension().has_skylight {
            return;
        }

        let window = ChunkWindow::new(level, pos.0.x >> 4, pos.0.z >> 4);
        let mut guards = LightGuardCache::new(&window);
        let props_lut = light_props_table();
        let meta_lut = light_meta_table();

        let Some((block_id, current_light)) =
            guards.get_block_and_light(pos.0.x, pos.0.y, pos.0.z, true)
        else {
            return;
        };
        let eff_opacity = unpack_eff_opacity(lookup_props(props_lut, block_id));
        let blocks_sky = (lookup_props(meta_lut, block_id) & META_BLOCKS_SKY) != 0;

        let expected_light = if blocks_sky {
            0
        } else if guards.has_open_sky_above(pos.0.x, pos.0.y, pos.0.z, self.max_y, props_lut) {
            15u8.saturating_sub(eff_opacity)
        } else {
            let mut best_light = 0u8;
            for &(dir, ddx, ddy, ddz) in &DIRS {
                let ny = pos.0.y + ddy;
                if ny < self.min_y || ny >= self.max_y {
                    continue;
                }
                let n_light = guards
                    .get_light(pos.0.x + ddx, ny, pos.0.z + ddz, true)
                    .unwrap_or(0);
                let potential = if n_light == 15 && dir == DIR_UP && eff_opacity == 0 {
                    15
                } else {
                    n_light.saturating_sub(1)
                };
                best_light = best_light.max(potential);
            }
            best_light.saturating_sub(eff_opacity)
        };

        if expected_light < current_light {
            guards.set_light(pos.0.x, pos.0.y, pos.0.z, true, expected_light);
            self.queue_sky_light_decrease(pos, current_light);
        } else if expected_light > current_light {
            guards.set_light(pos.0.x, pos.0.y, pos.0.z, true, expected_light);
            self.queue_sky_light_increase(pos, expected_light);
        }

        if expected_light >= current_light {
            self.check_neighbors_sky_light_updates(pos, expected_light);
        }
    }

    pub fn check_neighbors_sky_light_updates(&self, pos: BlockPos, current_light: u8) {
        if current_light > 0 {
            self.queue_sky_light_increase(pos, current_light);
        }
    }

    pub fn get_block_light_level_sync(&self, level: &Level, position: &BlockPos) -> Option<u8> {
        let (chunk_pos, relative) = position.chunk_and_chunk_relative_position();

        level.read_chunk_sync(&chunk_pos, |chunk| {
            let section_idx = (relative.y - chunk.section.min_y) as usize / 16;
            let light_engine = chunk.light_engine.lock().ok()?;

            light_engine
                .block_light
                .get(section_idx)?
                .get(
                    relative.x as usize,
                    (relative.y - chunk.section.min_y) as usize % 16,
                    relative.z as usize,
                )
                .into()
        })?
    }

    pub fn get_sky_light_level_sync(&self, level: &Level, position: &BlockPos) -> u8 {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let section_index =
                    (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;

                let light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.sky_light.len() {
                    return 15;
                }

                light_engine.sky_light[section_index].get(
                    relative.x as usize,
                    (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE,
                    relative.z as usize,
                )
            })
            .unwrap_or(0)
    }

    pub fn get_block_light_level(&self, level: &Arc<Level>, position: &BlockPos) -> Option<u8> {
        let (chunk_pos, relative) = position.chunk_and_chunk_relative_position();

        level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let section_idx = (relative.y - chunk.section.min_y) as usize / 16;
                chunk
                    .light_engine
                    .lock()
                    .ok()?
                    .block_light
                    .get(section_idx)
                    .map(|section| {
                        section.get(
                            relative.x as usize,
                            (relative.y - chunk.section.min_y) as usize % 16,
                            relative.z as usize,
                        )
                    })
            })
            .flatten()
    }

    pub fn set_block_light_level(
        &self,
        level: &Arc<Level>,
        position: &BlockPos,
        light_level: u8,
    ) -> Result<(), String> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level.read_chunk_sync(&chunk_coordinate, |chunk| {
            let section_index = (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;
            {
                let mut light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.block_light.len() {
                    return Err("Invalid section index".to_string());
                }
                let relative_y = (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE;
                light_engine.block_light[section_index].set(
                    relative.x as usize,
                    relative_y,
                    relative.z as usize,
                    light_level,
                );
            };
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            Ok(())
        });
        Ok(())
    }

    pub fn get_sky_light_level(&self, level: &Arc<Level>, position: &BlockPos) -> u8 {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let section_index =
                    (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;

                let light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.sky_light.len() {
                    return 15;
                }

                light_engine.sky_light[section_index].get(
                    relative.x as usize,
                    (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE,
                    relative.z as usize,
                )
            })
            .unwrap_or(0)
    }

    pub fn set_sky_light_level(
        &self,
        level: &Arc<Level>,
        position: &BlockPos,
        light_level: u8,
    ) -> Result<(), String> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level.read_chunk_sync(&chunk_coordinate, |chunk| {
            let section_index = (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;
            {
                let mut light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.sky_light.len() {
                    return Err("Invalid section index".to_string());
                }
                let relative_y = (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE;
                light_engine.sky_light[section_index].set(
                    relative.x as usize,
                    relative_y,
                    relative.z as usize,
                    light_level,
                );
            };
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            Ok(())
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkData;
    use crate::chunk::format::LightContainer;
    use pumpkin_config::world::LevelConfig;
    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;
    use tempfile::TempDir;

    fn make_lit_chunk(cx: i32, cz: i32) -> Arc<ChunkData> {
        let chunk = ChunkData::empty_sync(cx, cz);
        let section_count = chunk.section.count;
        {
            let mut l = chunk.light_engine.lock().unwrap();
            l.sky_light = vec![LightContainer::new_empty(15); section_count].into_boxed_slice();
            l.block_light = vec![LightContainer::new_empty(0); section_count].into_boxed_slice();
        };
        chunk
    }

    #[tokio::test]
    async fn runtime_torch_and_sky_overhang_updates_across_chunk_border() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        // Load 2 adjacent chunks (0, 0) and (1, 0) with open sky = 15 and block light = 0.
        level
            .loaded_chunks
            .insert(Vector2::new(0, 0), make_lit_chunk(0, 0));
        level
            .loaded_chunks
            .insert(Vector2::new(1, 0), make_lit_chunk(1, 0));

        // 1. Place glowstone (lum 15) at x = 15, y = 10, z = 8 (right on chunk border)
        let src1 = BlockPos::new(15, 10, 8);
        level.read_chunk_sync(&Vector2::new(0, 0), |c| {
            c.set_block_absolute_y_if(15, 10, 8, Block::GLOWSTONE.default_state.id, |_| true);
        });
        level.light_engine.update_lighting_at(&level, src1);

        assert_eq!(
            level.light_engine.get_block_light_level(&level, &src1),
            Some(15)
        );
        assert_eq!(
            level
                .light_engine
                .get_block_light_level(&level, &BlockPos::new(16, 10, 8)),
            Some(14)
        );
        assert_eq!(
            level
                .light_engine
                .get_block_light_level(&level, &BlockPos::new(18, 10, 8)),
            Some(12)
        );

        // 2. Place a second glowstone at x = 19, y = 10, z = 8, then remove src1 -> src2 survives.
        let src2 = BlockPos::new(19, 10, 8);
        level.read_chunk_sync(&Vector2::new(1, 0), |c| {
            c.set_block_absolute_y_if(3, 10, 8, Block::GLOWSTONE.default_state.id, |_| true);
        });
        level.light_engine.update_lighting_at(&level, src2);

        level.read_chunk_sync(&Vector2::new(0, 0), |c| {
            c.set_block_absolute_y_if(15, 10, 8, Block::AIR.default_state.id, |_| true);
        });
        level.light_engine.update_lighting_at(&level, src1);

        // src1 is 4 blocks from src2 -> block light should be 15 - 4 = 11 (not 0!)
        assert_eq!(
            level.light_engine.get_block_light_level(&level, &src1),
            Some(11)
        );
        assert_eq!(
            level.light_engine.get_block_light_level(&level, &src2),
            Some(15)
        );

        // 3. Sky light: place stone roof at (5, 20, 5) -> (5, 20, 5) becomes 0, (5, 19, 5) gets 14
        // from horizontal open-sky neighbors (no dark-hole regression under roof!).
        let roof = BlockPos::new(5, 20, 5);
        level.read_chunk_sync(&Vector2::new(0, 0), |c| {
            c.set_block_absolute_y_if(5, 20, 5, Block::STONE.default_state.id, |_| true);
        });
        level.light_engine.update_lighting_at(&level, roof);

        assert_eq!(level.light_engine.get_sky_light_level(&level, &roof), 0);
        assert_eq!(
            level
                .light_engine
                .get_sky_light_level(&level, &BlockPos::new(5, 19, 5)),
            14
        );

        // 4. Break the roof -> direct sky light 15 restores down the column.
        level.read_chunk_sync(&Vector2::new(0, 0), |c| {
            c.set_block_absolute_y_if(5, 20, 5, Block::AIR.default_state.id, |_| true);
        });
        level.light_engine.update_lighting_at(&level, roof);

        assert_eq!(level.light_engine.get_sky_light_level(&level, &roof), 15);
        assert_eq!(
            level
                .light_engine
                .get_sky_light_level(&level, &BlockPos::new(5, 19, 5)),
            15
        );

        level.shutdown().await;
    }
}
