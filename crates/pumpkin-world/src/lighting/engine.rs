use std::collections::VecDeque;
use std::sync::RwLockReadGuard;

use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::{BlockDirection, BlockState, BlockStateId};
use pumpkin_util::math::position::BlockPos;

use crate::ProtoChunk;
use crate::chunk::ChunkHeightmapType;
use crate::chunk::format::LightContainer;
use crate::chunk::palette::BlockPalette;
use crate::chunk_system::Chunk;
use crate::chunk_system::generation_cache::Cache;
use crate::generation::height_limit::HeightLimitView;
use crate::generation::proto_chunk::GenerationCache;
use crate::lighting::props::{
    light_props_table, lookup_props, unpack_block_opacity, unpack_eff_opacity, unpack_luminance,
};
use crate::lighting::storage::{get_block_light, get_sky_light, set_block_light, set_sky_light};

const DIR_WEST: u32 = 0; // -x
const DIR_EAST: u32 = 1; // +x
const DIR_NORTH: u32 = 2; // -z
const DIR_SOUTH: u32 = 3; // +z
const DIR_DOWN: u32 = 4; // -y
const DIR_UP: u32 = 5; // +y
const DIR_NONE: u32 = 7;

const SKY_DIM: usize = 18;
const SKY_PLANE: usize = SKY_DIM * SKY_DIM; // 324

#[inline]
const fn pack_sky(lx: usize, lz: usize, ly: usize, skip_dir: u32) -> u32 {
    (lx as u32) | ((lz as u32) << 5) | ((ly as u32) << 10) | (skip_dir << 22)
}

#[inline]
const fn pack_block(rx: usize, rz: usize, ry: usize, skip_dir: u8) -> u64 {
    (rx as u64) | ((rz as u64) << 16) | ((ry as u64) << 32) | ((skip_dir as u64) << 48)
}

#[inline]
fn for_each_emissive_section(emissive_mask: u64, num_secs: usize, mut f: impl FnMut(usize)) {
    if emissive_mask == 0 || num_secs == 0 {
        return;
    }
    let low_limit = num_secs.min(63);
    let low_mask = if low_limit == 63 {
        emissive_mask & !(1u64 << 63)
    } else {
        emissive_mask & ((1u64 << low_limit) - 1)
    };
    let mut m = low_mask;
    while m != 0 {
        let sec = m.trailing_zeros() as usize;
        f(sec);
        m &= m - 1;
    }
    if (emissive_mask & (1u64 << 63)) != 0 {
        for sec in 63..num_secs {
            f(sec);
        }
    }
}

#[derive(Clone, Copy)]
struct TouchedSection {
    slot: usize,
    cidx: usize,
    sec: usize,
    dirty: bool,
}

#[inline]
fn materialize_block_slab(
    cache: &Cache,
    section_map: &mut [u16],
    slabs: &mut Vec<Box<[u8; 4096]>>,
    touched: &mut Vec<TouchedSection>,
    slot: usize,
    cidx: usize,
    sec: usize,
) -> usize {
    let slab_idx = touched.len();
    if slab_idx == slabs.len() {
        slabs.push(Box::new([0u8; 4096]));
    }
    let slab = &mut *slabs[slab_idx];
    match &cache.chunks[cidx] {
        Chunk::Proto(c) => {
            if let Some(container) = c.light.block_light.get(sec) {
                container.unpack_into_slab(slab);
            } else {
                slab.fill(0);
            }
        }
        Chunk::Level(lvl) => {
            let light_lock = lvl
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(container) = light_lock.block_light.get(sec) {
                container.unpack_into_slab(slab);
            } else {
                slab.fill(0);
            }
        }
    }
    section_map[slot] = slab_idx as u16;
    touched.push(TouchedSection {
        slot,
        cidx,
        sec,
        dirty: false,
    });
    slab_idx
}

enum ChunkBlocks<'a> {
    Proto {
        flat: &'a [BlockStateId],
        bottom_y: i32,
        height: i32,
        emissive_mask: u64,
    },
    Level {
        sections: RwLockReadGuard<'a, Box<[BlockPalette]>>,
        min_y: i32,
    },
}

impl ChunkBlocks<'_> {
    #[inline]
    fn get_block(&self, lx: usize, y: i32, lz: usize) -> BlockStateId {
        match self {
            Self::Proto {
                flat,
                bottom_y,
                height,
                ..
            } => {
                let ly = y - *bottom_y;
                if ly < 0 || ly >= *height {
                    return BlockStateId::AIR;
                }
                let ly = ly as usize;
                let idx = (ly >> 4) * BlockPalette::VOLUME + lx * 256 + (ly & 15) * 16 + lz;
                flat.get(idx).copied().unwrap_or(BlockStateId::AIR)
            }
            Self::Level { sections, min_y } => {
                let ly = y - *min_y;
                if ly < 0 {
                    return BlockStateId::AIR;
                }
                let ly = ly as usize;
                sections
                    .get(ly >> 4)
                    .map_or(BlockStateId::AIR, |palette| palette.get(lx, ly & 15, lz))
            }
        }
    }
}

/// Stack-backed view over `Cache::chunks` block data so lighting never acquires
/// per-block locks or matches `Chunk` inside inner BFS loops.
#[expect(
    clippy::large_enum_variant,
    reason = "Small 3x3 cache path avoids heap allocation in the 99% worldgen case"
)]
enum CacheBlockView<'a> {
    Small([Option<ChunkBlocks<'a>>; 9]),
    Large(Vec<ChunkBlocks<'a>>),
}

impl<'a> CacheBlockView<'a> {
    fn from_cache(cache: &'a Cache) -> Self {
        let map_chunk = |chunk: &'a Chunk| match chunk {
            Chunk::Proto(c) => ChunkBlocks::Proto {
                flat: &c.flat_block_map,
                bottom_y: i32::from(c.bottom_y()),
                height: i32::from(c.height()),
                emissive_mask: c.emissive_sections_mask,
            },
            Chunk::Level(lvl) => ChunkBlocks::Level {
                sections: lvl
                    .section
                    .block_sections
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                min_y: lvl.section.min_y,
            },
        };

        if cache.chunks.len() <= 9 {
            let mut arr: [Option<ChunkBlocks<'a>>; 9] = std::array::from_fn(|_| None);
            for (slot, chunk) in arr.iter_mut().zip(&cache.chunks) {
                *slot = Some(map_chunk(chunk));
            }
            Self::Small(arr)
        } else {
            Self::Large(cache.chunks.iter().map(map_chunk).collect())
        }
    }

    #[inline]
    fn get_chunk(&self, idx: usize) -> Option<&ChunkBlocks<'a>> {
        match self {
            Self::Small(arr) => arr.get(idx).and_then(Option::as_ref),
            Self::Large(vec) => vec.get(idx),
        }
    }

    #[inline]
    fn get_block(&self, chunk_idx: usize, lx: usize, y: i32, lz: usize) -> BlockStateId {
        self.get_chunk(chunk_idx)
            .map_or(BlockStateId::AIR, |c| c.get_block(lx, y, lz))
    }
}

pub trait LightProvider {
    fn get_light(cache: &Cache, pos: BlockPos) -> u8;
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8);
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8;
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    );
    fn propagate_level(current_level: u8, opacity: u8, dir: BlockDirection) -> u8;
}

pub struct BlockLightProvider;
impl LightProvider for BlockLightProvider {
    #[inline]
    fn get_light(cache: &Cache, pos: BlockPos) -> u8 {
        get_block_light(cache, pos)
    }
    #[inline]
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8) {
        set_block_light(cache, pos, level);
    }
    #[inline]
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8 {
        chunk
            .light
            .block_light
            .get(section_idx)
            .map_or(0, |c| c.get(lx, ly, lz))
    }
    #[inline]
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    ) {
        if let Some(c) = chunk.light.block_light.get_mut(section_idx) {
            c.set(lx, ly, lz, level);
        }
    }
    #[inline]
    fn propagate_level(current_level: u8, opacity: u8, _dir: BlockDirection) -> u8 {
        current_level.saturating_sub(opacity.max(1))
    }
}

pub struct SkyLightProvider;
impl LightProvider for SkyLightProvider {
    #[inline]
    fn get_light(cache: &Cache, pos: BlockPos) -> u8 {
        get_sky_light(cache, pos)
    }
    #[inline]
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8) {
        set_sky_light(cache, pos, level);
    }
    #[inline]
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8 {
        chunk
            .light
            .sky_light
            .get(section_idx)
            .map_or(15, |c| c.get(lx, ly, lz))
    }
    #[inline]
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    ) {
        if let Some(c) = chunk.light.sky_light.get_mut(section_idx) {
            c.set(lx, ly, lz, level);
        }
    }
    #[inline]
    fn propagate_level(current_level: u8, opacity: u8, dir: BlockDirection) -> u8 {
        if current_level == 15 && dir == BlockDirection::Down && opacity == 0 {
            return 15;
        }
        current_level.saturating_sub(opacity.max(1))
    }
}

#[derive(Clone, Copy)]
pub struct PropagationEntry {
    pos: BlockPos,
    skip_direction: Option<BlockDirection>,
}

pub struct VisitedBitSet {
    bits: Vec<u64>,
    dirty_words: Vec<usize>,
    min_x: i32,
    min_y: i32,
    min_z: i32,
    size_x: usize,
    size_y: usize,
    size_z: usize,
}

impl Default for VisitedBitSet {
    fn default() -> Self {
        Self::new()
    }
}

impl VisitedBitSet {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bits: Vec::new(),
            dirty_words: Vec::new(),
            min_x: 0,
            min_y: 0,
            min_z: 0,
            size_x: 0,
            size_y: 0,
            size_z: 0,
        }
    }

    pub fn ensure_capacity(
        &mut self,
        min_x: i32,
        min_y: i32,
        min_z: i32,
        size_x: usize,
        size_y: usize,
        size_z: usize,
    ) {
        self.min_x = min_x;
        self.min_y = min_y;
        self.min_z = min_z;
        self.size_x = size_x;
        self.size_y = size_y;
        self.size_z = size_z;
        let total = size_x * size_y * size_z;
        let words = total.div_ceil(64);
        if self.bits.len() == words {
            self.clear();
        } else {
            self.dirty_words.clear();
            self.bits.clear();
            self.bits.resize(words, 0);
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        for &word in &self.dirty_words {
            self.bits[word] = 0;
        }
        self.dirty_words.clear();
    }

    #[inline]
    pub fn test_and_set(&mut self, x: i32, y: i32, z: i32) -> bool {
        let lx = (x - self.min_x) as usize;
        let ly = (y - self.min_y) as usize;
        let lz = (z - self.min_z) as usize;
        if lx >= self.size_x || ly >= self.size_y || lz >= self.size_z {
            return false;
        }
        let idx = (ly * self.size_z + lz) * self.size_x + lx;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if let Some(w) = self.bits.get_mut(word) {
            let prev = *w;
            if prev & mask != 0 {
                return false;
            }
            if prev == 0 {
                self.dirty_words.push(word);
            }
            *w = prev | mask;
            true
        } else {
            false
        }
    }

    #[inline]
    #[must_use]
    pub fn is_visited(&self, x: i32, y: i32, z: i32) -> bool {
        let lx = (x - self.min_x) as usize;
        let ly = (y - self.min_y) as usize;
        let lz = (z - self.min_z) as usize;
        if lx >= self.size_x || ly >= self.size_y || lz >= self.size_z {
            return true;
        }
        let idx = (ly * self.size_z + lz) * self.size_x + lx;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if let Some(&w) = self.bits.get(word) {
            (w & mask) != 0
        } else {
            true
        }
    }
}

pub struct LightPropagator<P: LightProvider> {
    pub(crate) queue: VecDeque<PropagationEntry>,
    pub(crate) visited: VisitedBitSet,
    pub(crate) decrease_queue: VecDeque<(BlockPos, u8)>,
    /// Reusable flat `u8` sky-light grid for Starlight worldgen passes.
    grid: Vec<u8>,
    /// Reusable 16-level sky-light radix buckets (`2..=15`) storing `pack_sky(lx, lz, ly, skip)`.
    buckets: [Vec<u32>; 16],
    /// Reusable 16-level block-light radix buckets (`2..=15`) storing `pack_block(rx, rz, ry, skip)`.
    block_buckets: [Vec<u64>; 16],
    /// Direct map from `(chunk_idx * total_secs + sec)` to pooled slab index (`u16::MAX` = untouched).
    section_map: Vec<u16>,
    /// Thread-local pool of 4 KiB `[y][z][x]` block-light section slabs (never shrunk between chunks).
    slabs: Vec<Box<[u8; 4096]>>,
    /// Sections materialized during the active block-light pass (drives O(touched) cleanup & flush).
    touched_sections: Vec<TouchedSection>,
    /// Reusable cache-relative source buffer `(rx, ry, rz, lum)` for worldgen block-light scans.
    sources: Vec<(usize, usize, usize, u8)>,
    _marker: std::marker::PhantomData<P>,
}

impl<P: LightProvider> LightPropagator<P> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            visited: VisitedBitSet::new(),
            decrease_queue: VecDeque::new(),
            grid: Vec::new(),
            buckets: std::array::from_fn(|_| Vec::new()),
            block_buckets: std::array::from_fn(|_| Vec::new()),
            section_map: Vec::new(),
            slabs: Vec::new(),
            touched_sections: Vec::new(),
            sources: Vec::new(),
            _marker: std::marker::PhantomData,
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.visited.clear();
        self.decrease_queue.clear();
        for bucket in &mut self.buckets {
            bucket.clear();
        }
        for bucket in &mut self.block_buckets {
            bucket.clear();
        }
        for touched in &self.touched_sections {
            if let Some(slot) = self.section_map.get_mut(touched.slot) {
                *slot = u16::MAX;
            }
        }
        self.touched_sections.clear();
        self.sources.clear();
    }

    pub fn propagate(&mut self, cache: &mut Cache) {
        let min_x = cache.x * 16;
        let min_z = cache.z * 16;
        let max_x = min_x + cache.size * 16;
        let max_z = min_z + cache.size * 16;
        self.propagate_with_bounds(cache, min_x, max_x, min_z, max_z);
    }

    #[expect(clippy::too_many_lines)]
    pub fn propagate_with_bounds(
        &mut self,
        cache: &mut Cache,
        min_x: i32,
        max_x: i32,
        min_z: i32,
        max_z: i32,
    ) {
        if self.queue.is_empty() {
            return;
        }
        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;
        let min_y = cache.bottom_y() as i32;
        let max_y = min_y + cache.height() as i32;

        let size_x = (max_x - min_x).max(0) as usize;
        let size_z = (max_z - min_z).max(0) as usize;
        let size_y = (max_y - min_y) as usize;
        self.visited
            .ensure_capacity(min_x, min_y, min_z, size_x, size_y, size_z);

        let props_lut = light_props_table();

        while let Some(entry) = self.queue.pop_front() {
            let pos = entry.pos;

            let current_light = P::get_light(cache, pos);
            if current_light <= 1 {
                continue;
            }

            for dir in BlockDirection::all() {
                if let Some(skip_dir) = entry.skip_direction
                    && dir == skip_dir
                {
                    continue;
                }

                let neighbor_pos = pos.offset(dir.to_offset());
                let nx = neighbor_pos.0.x;
                let ny = neighbor_pos.0.y;
                let nz = neighbor_pos.0.z;

                if self.visited.is_visited(nx, ny, nz) {
                    continue;
                }

                if ny < min_y || ny >= max_y {
                    continue;
                }

                let rel_x = (nx >> 4) - cache_x;
                let rel_z = (nz >> 4) - cache_z;
                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }

                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                let local_x = (nx & 15) as usize;
                let local_z = (nz & 15) as usize;

                let section_idx = ((ny - min_y) >> 4) as usize;
                let local_y = (ny & 15) as usize;

                let max_possible = if current_light == 15 && dir == BlockDirection::Down {
                    15
                } else {
                    current_light - 1
                };

                let (opacity, neighbor_light) = match &cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let light = P::get_light_proto(c, section_idx, local_x, local_y, local_z);
                        if light >= max_possible {
                            continue;
                        }
                        let local_y_proto = ny - min_y;
                        let state_id =
                            c.get_block_state_raw(local_x as i32, local_y_proto, local_z as i32);
                        let op = if state_id == BlockStateId::AIR {
                            0
                        } else {
                            unpack_eff_opacity(lookup_props(props_lut, state_id))
                        };
                        (op, light)
                    }
                    Chunk::Level(lvl) => {
                        let light = P::get_light(cache, neighbor_pos);
                        if light >= max_possible {
                            continue;
                        }
                        let state_id = lvl
                            .section
                            .get_block_absolute_y(local_x, ny, local_z)
                            .unwrap_or(BlockStateId::AIR);
                        let op = if state_id == BlockStateId::AIR {
                            0
                        } else {
                            unpack_eff_opacity(lookup_props(props_lut, state_id))
                        };
                        (op, light)
                    }
                };

                let new_level = P::propagate_level(current_light, opacity, dir);

                if new_level > neighbor_light {
                    match &mut cache.chunks[chunk_idx] {
                        Chunk::Proto(c) => {
                            P::set_light_proto(
                                c,
                                section_idx,
                                local_x,
                                local_y,
                                local_z,
                                new_level,
                            );
                        }
                        Chunk::Level(_) => {
                            P::set_light(cache, neighbor_pos, new_level);
                        }
                    }

                    if new_level > 1 && self.visited.test_and_set(nx, ny, nz) {
                        self.queue.push_back(PropagationEntry {
                            pos: neighbor_pos,
                            skip_direction: Some(dir.opposite()),
                        });
                    }
                }
            }
        }
    }

    pub fn process_decrease_queue(&mut self, cache: &mut Cache) {
        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;
        let props_lut = light_props_table();

        while let Some((pos, old_val)) = self.decrease_queue.pop_front() {
            for dir in BlockDirection::all() {
                let neighbor_pos = pos.offset(dir.to_offset());

                let (cx, _rel) = neighbor_pos.chunk_and_chunk_relative_position();
                let rel_x = cx.x - cache_x;
                let rel_z = cx.y - cache_z;

                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }

                let neighbor_light = P::get_light(cache, neighbor_pos);
                if neighbor_light == 0 {
                    continue;
                }

                let state_id = cache.get_block_state(&neighbor_pos.0);
                let opacity = unpack_eff_opacity(lookup_props(props_lut, state_id));

                let predicted = P::propagate_level(old_val, opacity, dir);

                if neighbor_light == predicted || neighbor_light < old_val {
                    P::set_light(cache, neighbor_pos, 0);
                    self.decrease_queue
                        .push_back((neighbor_pos, neighbor_light));
                } else if neighbor_light >= old_val {
                    let nx = neighbor_pos.0.x;
                    let ny = neighbor_pos.0.y;
                    let nz = neighbor_pos.0.z;
                    self.queue.push_back(PropagationEntry {
                        pos: neighbor_pos,
                        skip_direction: None,
                    });
                    self.visited.test_and_set(nx, ny, nz);
                }
            }
        }

        self.propagate(cache);
    }
}

pub type BlockLightPropagator = LightPropagator<BlockLightProvider>;
pub type SkyLightPropagator = LightPropagator<SkyLightProvider>;

impl<P: LightProvider> Default for LightPropagator<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockLightPropagator {
    /// Starlight-style section-slab block-light initialization for worldgen.
    ///
    /// Uses `ProtoChunk.emissive_sections_mask` (and palette pre-filtering on `Chunk::Level`)
    /// to skip non-emissive sections in O(1), exits immediately when no emitters exist, runs
    /// zero-division 15-level Dial's BFS over lazily materialized 4 KiB pooled section slabs
    /// (rejecting solid blocks before ever touching a slab), and bulk-packs ONLY dirty slabs.
    #[expect(clippy::too_many_lines)]
    pub fn propagate_light(&mut self, cache: &mut Cache) {
        self.sources.clear();
        for bucket in &mut self.block_buckets {
            bucket.clear();
        }

        let min_y = cache.bottom_y() as i32;
        let height = cache.height() as i32;
        let max_y = min_y + height;
        let total_secs = (height as usize) >> 4;
        if total_secs == 0 || cache.chunks.is_empty() {
            return;
        }

        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;
        let cache_size_u = cache_size as usize;
        let max_rx = cache_size_u * 16;
        let max_rz = cache_size_u * 16;
        let max_ry = height as usize;
        let center_x = cache_x + (cache_size / 2);
        let center_z = cache_z + (cache_size / 2);

        let props_lut = light_props_table();

        // Phase 1: Scan ONLY emissive sections of the center chunk and 1-block neighbor rim.
        {
            let block_view = CacheBlockView::from_cache(cache);

            // 1a. Center chunk (16x16)
            let center_rel_x = center_x - cache_x;
            let center_rel_z = center_z - cache_z;
            if center_rel_x >= 0
                && center_rel_x < cache_size
                && center_rel_z >= 0
                && center_rel_z < cache_size
            {
                let center_idx = (center_rel_x * cache_size + center_rel_z) as usize;
                let rx_base = (center_rel_x as usize) * 16;
                let rz_base = (center_rel_z as usize) * 16;
                match block_view.get_chunk(center_idx) {
                    Some(ChunkBlocks::Proto {
                        flat,
                        bottom_y: proto_bottom_y,
                        emissive_mask,
                        ..
                    }) => {
                        let num_secs = (flat.len() >> 12).min(total_secs);
                        for_each_emissive_section(*emissive_mask, num_secs, |sec| {
                            let base_y = *proto_bottom_y + (sec as i32) * 16;
                            let sec_slice = &flat[sec * 4096..(sec + 1) * 4096];
                            for (i, &state_id) in sec_slice.iter().enumerate() {
                                let lum = unpack_luminance(lookup_props(props_lut, state_id));
                                if lum != 0 {
                                    let lx = i >> 8;
                                    let ly = (i >> 4) & 15;
                                    let lz = i & 15;
                                    let wy = base_y + ly as i32;
                                    if wy >= min_y && wy < max_y {
                                        self.sources.push((
                                            rx_base + lx,
                                            (wy - min_y) as usize,
                                            rz_base + lz,
                                            lum,
                                        ));
                                    }
                                }
                            }
                        });
                    }
                    Some(ChunkBlocks::Level {
                        sections,
                        min_y: lvl_min_y,
                    }) => {
                        for (sec, palette) in sections.iter().enumerate() {
                            if !palette.contains_matching(|id| {
                                unpack_luminance(lookup_props(props_lut, id)) != 0
                            }) {
                                continue;
                            }
                            let base_y = *lvl_min_y + (sec as i32) * 16;
                            for ly in 0..16 {
                                let wy = base_y + ly as i32;
                                if wy < min_y || wy >= max_y {
                                    continue;
                                }
                                let ry = (wy - min_y) as usize;
                                for lz in 0..16 {
                                    for lx in 0..16 {
                                        let id = palette.get(lx, ly, lz);
                                        let lum = unpack_luminance(lookup_props(props_lut, id));
                                        if lum != 0 {
                                            self.sources.push((
                                                rx_base + lx,
                                                ry,
                                                rz_base + lz,
                                                lum,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    None => {}
                }
            }

            // 1b. 1-block neighbor rim (at most 68 columns across 8 neighbors, filtered by emissive_mask)
            for &(rx_off, rz_off, x_start, x_end, z_start, z_end) in &[
                (-1, 0, 15usize, 16usize, 0usize, 16usize), // West edge
                (1, 0, 0, 1, 0, 16),                        // East edge
                (0, -1, 0, 16, 15, 16),                     // North edge
                (0, 1, 0, 16, 0, 1),                        // South edge
                (-1, -1, 15, 16, 15, 16),                   // NW corner
                (1, -1, 0, 1, 15, 16),                      // NE corner
                (-1, 1, 15, 16, 0, 1),                      // SW corner
                (1, 1, 0, 1, 0, 1),                         // SE corner
            ] {
                let rel_x = (center_x + rx_off) - cache_x;
                let rel_z = (center_z + rz_off) - cache_z;
                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                let rx_base = (rel_x as usize) * 16;
                let rz_base = (rel_z as usize) * 16;
                match block_view.get_chunk(chunk_idx) {
                    Some(ChunkBlocks::Proto {
                        flat,
                        bottom_y: proto_bottom_y,
                        emissive_mask,
                        ..
                    }) => {
                        let num_secs = (flat.len() >> 12).min(total_secs);
                        for_each_emissive_section(*emissive_mask, num_secs, |sec| {
                            let sec_base = sec * 4096;
                            let base_y = *proto_bottom_y + (sec as i32) * 16;
                            for lx in x_start..x_end {
                                let x_base = sec_base + lx * 256;
                                for ly in 0..16 {
                                    let wy = base_y + ly as i32;
                                    if wy < min_y || wy >= max_y {
                                        continue;
                                    }
                                    let ry = (wy - min_y) as usize;
                                    let row_base = x_base + ly * 16;
                                    for lz in z_start..z_end {
                                        let id = flat[row_base + lz];
                                        let lum = unpack_luminance(lookup_props(props_lut, id));
                                        if lum != 0 {
                                            self.sources.push((
                                                rx_base + lx,
                                                ry,
                                                rz_base + lz,
                                                lum,
                                            ));
                                        }
                                    }
                                }
                            }
                        });
                    }
                    Some(ChunkBlocks::Level {
                        sections,
                        min_y: lvl_min_y,
                    }) => {
                        for (sec, palette) in sections.iter().enumerate() {
                            if !palette.contains_matching(|id| {
                                unpack_luminance(lookup_props(props_lut, id)) != 0
                            }) {
                                continue;
                            }
                            let base_y = *lvl_min_y + (sec as i32) * 16;
                            for ly in 0..16 {
                                let wy = base_y + ly as i32;
                                if wy < min_y || wy >= max_y {
                                    continue;
                                }
                                let ry = (wy - min_y) as usize;
                                for lz in z_start..z_end {
                                    for lx in x_start..x_end {
                                        let id = palette.get(lx, ly, lz);
                                        let lum = unpack_luminance(lookup_props(props_lut, id));
                                        if lum != 0 {
                                            self.sources.push((
                                                rx_base + lx,
                                                ry,
                                                rz_base + lz,
                                                lum,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    None => {}
                }
            }

            if self.sources.is_empty() {
                return;
            }

            // Phase 2: Ensure section_map capacity and stamp sources into lazily materialized slabs.
            let total_slots = cache.chunks.len() * total_secs;
            if self.section_map.len() < total_slots {
                self.section_map.resize(total_slots, u16::MAX);
            }
            self.touched_sections.clear();

            for &(rx, ry, rz, lum) in &self.sources {
                let cidx = (rx >> 4) * cache_size_u + (rz >> 4);
                let sec = ry >> 4;
                let slot = cidx * total_secs + sec;
                let slab_idx = match self.section_map[slot] {
                    u16::MAX => materialize_block_slab(
                        cache,
                        &mut self.section_map,
                        &mut self.slabs,
                        &mut self.touched_sections,
                        slot,
                        cidx,
                        sec,
                    ),
                    id => id as usize,
                };
                let local_idx = ((ry & 15) << 8) | ((rz & 15) << 4) | (rx & 15);
                if lum > self.slabs[slab_idx][local_idx] {
                    self.slabs[slab_idx][local_idx] = lum;
                    self.touched_sections[slab_idx].dirty = true;
                }
                if lum > 1 {
                    self.block_buckets[lum as usize].push(pack_block(rx, rz, ry, DIR_NONE as u8));
                }
            }

            // Phase 3: Zero-division 15-level Dial's BFS over lazily materialized 4 KiB slabs.
            for level in (2u8..=15u8).rev() {
                let max_n = level - 1;
                while let Some(packed) = self.block_buckets[level as usize].pop() {
                    let rx = (packed & 0xFFFF) as usize;
                    let rz = ((packed >> 16) & 0xFFFF) as usize;
                    let ry = ((packed >> 32) & 0xFFFF) as usize;
                    let skip_dir = (packed >> 48) as u8;

                    let cur_cidx = (rx >> 4) * cache_size_u + (rz >> 4);
                    let cur_sec = ry >> 4;
                    let cur_slab_id = self.section_map[cur_cidx * total_secs + cur_sec] as usize;
                    let cur_local = ((ry & 15) << 8) | ((rz & 15) << 4) | (rx & 15);
                    if self.slabs[cur_slab_id][cur_local] != level {
                        continue;
                    }

                    // 6 neighbors: West, East, North, South, Down, Up
                    let neighbors: [(u8, bool, usize, usize, usize); 6] = [
                        (DIR_WEST as u8, rx > 0, rx.wrapping_sub(1), ry, rz),
                        (DIR_EAST as u8, rx + 1 < max_rx, rx + 1, ry, rz),
                        (DIR_NORTH as u8, rz > 0, rx, ry, rz.wrapping_sub(1)),
                        (DIR_SOUTH as u8, rz + 1 < max_rz, rx, ry, rz + 1),
                        (DIR_DOWN as u8, ry > 0, rx, ry.wrapping_sub(1), rz),
                        (DIR_UP as u8, ry + 1 < max_ry, rx, ry + 1, rz),
                    ];

                    for (dir, in_bounds, nrx, nry, nrz) in neighbors {
                        if !in_bounds || dir == skip_dir {
                            continue;
                        }
                        let n_cidx = (nrx >> 4) * cache_size_u + (nrz >> 4);
                        let n_sec = nry >> 4;
                        let n_slot = n_cidx * total_secs + n_sec;
                        let n_local = ((nry & 15) << 8) | ((nrz & 15) << 4) | (nrx & 15);

                        let slab_id = self.section_map[n_slot];
                        if slab_id != u16::MAX && self.slabs[slab_id as usize][n_local] >= max_n {
                            continue;
                        }

                        // Reject solid blocks (stone/deepslate/bedrock -> new_l == 0) BEFORE
                        // materializing or unpacking a neighbor slab.
                        let state_id =
                            block_view.get_block(n_cidx, nrx & 15, min_y + nry as i32, nrz & 15);
                        let op = unpack_block_opacity(lookup_props(props_lut, state_id));
                        let new_l = level.saturating_sub(op);
                        if new_l == 0 {
                            continue;
                        }

                        let n_slab_idx = if slab_id == u16::MAX {
                            materialize_block_slab(
                                cache,
                                &mut self.section_map,
                                &mut self.slabs,
                                &mut self.touched_sections,
                                n_slot,
                                n_cidx,
                                n_sec,
                            )
                        } else {
                            slab_id as usize
                        };

                        if new_l > self.slabs[n_slab_idx][n_local] {
                            self.slabs[n_slab_idx][n_local] = new_l;
                            self.touched_sections[n_slab_idx].dirty = true;
                            if new_l > 1 {
                                self.block_buckets[new_l as usize].push(pack_block(
                                    nrx,
                                    nrz,
                                    nry,
                                    dir ^ 1,
                                ));
                            }
                        }
                    }
                }
            }

            // Release immutable borrows before mutably flushing dirty slabs back into `cache.chunks`.
            drop(block_view);

            // Phase 4: Reset section_map slots (O(touched)) and bulk-pack ONLY dirty slabs.
            for (slab_idx, touched) in self.touched_sections.iter().enumerate() {
                self.section_map[touched.slot] = u16::MAX;
                if !touched.dirty {
                    continue;
                }
                match &mut cache.chunks[touched.cidx] {
                    Chunk::Proto(c) => {
                        if let Some(container) = c.light.block_light.get_mut(touched.sec) {
                            container.pack_from_slab(&self.slabs[slab_idx]);
                        }
                    }
                    Chunk::Level(lvl) => {
                        {
                            let mut light_lock = lvl
                                .light_engine
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if let Some(container) = light_lock.block_light.get_mut(touched.sec) {
                                container.pack_from_slab(&self.slabs[slab_idx]);
                            }
                        }
                        lvl.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            self.touched_sections.clear();
        }
    }
}

impl SkyLightPropagator {
    /// Starlight-style flat-array sky-light initialization for worldgen.
    ///
    /// Computes direct vertical sunlight into an L2-resident `18 × active_h × 18` flat `u8` grid,
    /// pre-filters seeds against flat neighbors, drains 15-level radix buckets with zero
    /// `VisitedBitSet` overhead, and bulk-packs `LightContainer` sections with automatic
    /// `Empty(v)` uniform compaction.
    #[expect(clippy::too_many_lines)]
    pub fn convert_light(&mut self, cache: &mut Cache) {
        for bucket in &mut self.buckets {
            bucket.clear();
        }

        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;
        let center_x = cache_x + (cache_size / 2);
        let center_z = cache_z + (cache_size / 2);

        let start_x = center_x * 16 - 1;
        let start_z = center_z * 16 - 1;

        let bottom_y = cache.bottom_y() as i32;
        let height = cache.height() as i32;
        let total_secs = (height as usize) >> 4;
        if total_secs == 0 {
            return;
        }

        // Precompute 18-entry coordinate -> (rel_chunk, local_coord) lookup tables.
        let mut rel_x_lut = [0i32; SKY_DIM];
        let mut local_x_lut = [0usize; SKY_DIM];
        let mut rel_z_lut = [0i32; SKY_DIM];
        let mut local_z_lut = [0usize; SKY_DIM];
        for i in 0..SKY_DIM {
            let wx = start_x + i as i32;
            let wz = start_z + i as i32;
            rel_x_lut[i] = (wx >> 4) - cache_x;
            local_x_lut[i] = (wx & 15) as usize;
            rel_z_lut[i] = (wz >> 4) - cache_z;
            local_z_lut[i] = (wz & 15) as usize;
        }

        // Phase 1: Gather 18x18 WorldSurface heights (locking each Chunk::Level heightmap at most once).
        let mut surface_heights = [bottom_y - 1; SKY_PLANE];
        let mut max_top_y = bottom_y;
        let mut max_center_top_y = bottom_y;

        for (rcx_off, x_range) in [(-1, 0..1usize), (0, 1..17usize), (1, 17..18usize)] {
            let rel_x = (center_x + rcx_off) - cache_x;
            if rel_x < 0 || rel_x >= cache_size {
                continue;
            }
            for (rcz_off, z_range) in [(-1, 0..1usize), (0, 1..17usize), (1, 17..18usize)] {
                let rel_z = (center_z + rcz_off) - cache_z;
                if rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let is_center = rcx_off == 0 && rcz_off == 0;
                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                match &cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        for lz in z_range {
                            let local_z = local_z_lut[lz] as i32;
                            let row = lz * SKY_DIM;
                            for lx in x_range.clone() {
                                let top_y =
                                    c.top_block_height_exclusive(local_x_lut[lx] as i32, local_z);
                                surface_heights[row + lx] = top_y;
                                if top_y > max_top_y {
                                    max_top_y = top_y;
                                }
                                if is_center && top_y > max_center_top_y {
                                    max_center_top_y = top_y;
                                }
                            }
                        }
                    }
                    Chunk::Level(lvl) => {
                        let hm = lvl
                            .heightmap
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let min_y = lvl.section.min_y;
                        for lz in z_range {
                            let wz = start_z + lz as i32;
                            let row = lz * SKY_DIM;
                            for lx in x_range.clone() {
                                let wx = start_x + lx as i32;
                                let top_y =
                                    hm.get(ChunkHeightmapType::WorldSurface, wx, wz, min_y) + 1;
                                surface_heights[row + lx] = top_y;
                                if top_y > max_top_y {
                                    max_top_y = top_y;
                                }
                                if is_center && top_y > max_center_top_y {
                                    max_center_top_y = top_y;
                                }
                            }
                        }
                    }
                }
            }
        }

        let max_active_sec =
            (((max_top_y + 1 - bottom_y).max(0) as usize) >> 4).min(total_secs.saturating_sub(1));
        let max_center_top_sec = (((max_center_top_y + 1 - bottom_y).max(0) as usize) >> 4)
            .min(total_secs.saturating_sub(1));
        let active_secs = (max_active_sec + 1).min(total_secs);
        let active_h = active_secs * 16;

        let props_lut = light_props_table();

        // Phase 2: Flat `18 x active_h x 18` sky-light grid (`idx = (ly * 18 + lz) * 18 + lx`).
        self.grid.clear();
        self.grid.resize(active_h * SKY_PLANE, 0);
        let mut min_lit_ly = active_h;

        // Preload any existing non-zero sky light on the 1-block neighbor rim (e.g. already-lit
        // Chunk::Level caves adjacent to this chunk).
        for (rcx_off, x_range) in [(-1, 0..1usize), (0, 1..17usize), (1, 17..18usize)] {
            let rel_x = (center_x + rcx_off) - cache_x;
            if rel_x < 0 || rel_x >= cache_size {
                continue;
            }
            for (rcz_off, z_range) in [(-1, 0..1usize), (0, 1..17usize), (1, 17..18usize)] {
                if rcx_off == 0 && rcz_off == 0 {
                    continue;
                }
                let rel_z = (center_z + rcz_off) - cache_z;
                if rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                match &cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let secs = active_secs.min(c.light.sky_light.len());
                        for sec in 0..secs {
                            let container = &c.light.sky_light[sec];
                            if matches!(container, LightContainer::Empty(0)) {
                                continue;
                            }
                            let base_ly = sec * 16;
                            if base_ly < min_lit_ly {
                                min_lit_ly = base_ly;
                            }
                            for sy in 0..16 {
                                let plane = (base_ly + sy) * SKY_PLANE;
                                for lz in z_range.clone() {
                                    let row = plane + lz * SKY_DIM;
                                    let local_z = local_z_lut[lz];
                                    for lx in x_range.clone() {
                                        self.grid[row + lx] =
                                            container.get(local_x_lut[lx], sy, local_z);
                                    }
                                }
                            }
                        }
                    }
                    Chunk::Level(lvl) => {
                        let light_lock = lvl
                            .light_engine
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let secs = active_secs.min(light_lock.sky_light.len());
                        for sec in 0..secs {
                            let container = &light_lock.sky_light[sec];
                            if matches!(container, LightContainer::Empty(0)) {
                                continue;
                            }
                            let base_ly = sec * 16;
                            if base_ly < min_lit_ly {
                                min_lit_ly = base_ly;
                            }
                            for sy in 0..16 {
                                let plane = (base_ly + sy) * SKY_PLANE;
                                for lz in z_range.clone() {
                                    let row = plane + lz * SKY_DIM;
                                    let local_z = local_z_lut[lz];
                                    for lx in x_range.clone() {
                                        self.grid[row + lx] =
                                            container.get(local_x_lut[lx], sy, local_z);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Phase 3: Direct downward sky-ray pass + Starlight 15-level Dial's BFS.
        {
            let block_view = CacheBlockView::from_cache(cache);

            // 3a. Direct vertical rays per column.
            for lz in 0..SKY_DIM {
                let rel_z = rel_z_lut[lz];
                if rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let local_z = local_z_lut[lz];
                let col_row = lz * SKY_DIM;
                for lx in 0..SKY_DIM {
                    let rel_x = rel_x_lut[lx];
                    if rel_x < 0 || rel_x >= cache_size {
                        continue;
                    }
                    let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                    let local_x = local_x_lut[lx];
                    let top_y = surface_heights[col_row + lx];
                    let open_start = ((top_y + 1 - bottom_y).max(0) as usize).min(active_h);

                    for ly in open_start..active_h {
                        self.grid[ly * SKY_PLANE + col_row + lx] = 15;
                    }

                    let mut last_lit_ly = open_start;
                    let mut light = 15u8;
                    let descend_start = (top_y - bottom_y).min(active_h as i32 - 1);
                    if descend_start >= 0 {
                        for ly in (0..=descend_start).rev() {
                            let state_id =
                                block_view.get_block(chunk_idx, local_x, bottom_y + ly, local_z);
                            let op = unpack_eff_opacity(lookup_props(props_lut, state_id));
                            light = light.saturating_sub(op);
                            let ly_u = ly as usize;
                            self.grid[ly_u * SKY_PLANE + col_row + lx] = light;
                            if light == 0 {
                                break;
                            }
                            last_lit_ly = ly_u;
                        }
                    }
                    if last_lit_ly < min_lit_ly {
                        min_lit_ly = last_lit_ly;
                    }
                }
            }

            // 3b. Seed only boundary cells that can actually brighten at least one neighbor.
            for lz in 0..SKY_DIM {
                let rel_z = rel_z_lut[lz];
                if rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let col_row = lz * SKY_DIM;
                for lx in 0..SKY_DIM {
                    let rel_x = rel_x_lut[lx];
                    if rel_x < 0 || rel_x >= cache_size {
                        continue;
                    }
                    let top_y = surface_heights[col_row + lx];
                    let north_top = if lz > 0 {
                        surface_heights[(lz - 1) * SKY_DIM + lx]
                    } else {
                        top_y
                    };
                    let south_top = if lz + 1 < SKY_DIM {
                        surface_heights[(lz + 1) * SKY_DIM + lx]
                    } else {
                        top_y
                    };
                    let west_top = if lx > 0 {
                        surface_heights[col_row + (lx - 1)]
                    } else {
                        top_y
                    };
                    let east_top = if lx + 1 < SKY_DIM {
                        surface_heights[col_row + (lx + 1)]
                    } else {
                        top_y
                    };
                    let max_neighbor_top = north_top.max(south_top).max(west_top).max(east_top);
                    let max_check_ly =
                        (max_neighbor_top.max(top_y) - bottom_y).min(active_h as i32 - 1);
                    if max_check_ly < 0 {
                        continue;
                    }

                    for ly in (0..=max_check_ly as usize).rev() {
                        let idx = ly * SKY_PLANE + col_row + lx;
                        let level = self.grid[idx];
                        if level <= 1 {
                            if level == 0 && bottom_y + ly as i32 <= top_y {
                                break;
                            }
                            continue;
                        }
                        let thresh = level - 1;
                        let down_thresh = if level == 15 { 15 } else { thresh };
                        let can_improve = (lx > 0 && self.grid[idx - 1] < thresh)
                            || (lx + 1 < SKY_DIM && self.grid[idx + 1] < thresh)
                            || (lz > 0 && self.grid[idx - SKY_DIM] < thresh)
                            || (lz + 1 < SKY_DIM && self.grid[idx + SKY_DIM] < thresh)
                            || (ly > 0 && self.grid[idx - SKY_PLANE] < down_thresh)
                            || (ly + 1 < active_h && self.grid[idx + SKY_PLANE] < thresh);
                        if can_improve {
                            let skip = if bottom_y + ly as i32 >= top_y {
                                DIR_UP
                            } else {
                                DIR_NONE
                            };
                            self.buckets[level as usize].push(pack_sky(lx, lz, ly, skip));
                        }
                    }
                }
            }

            // 3c. Zero-division Starlight 15-level Dial's BFS (level 15 down to 2).
            for level in (2u8..=15u8).rev() {
                while let Some(packed) = self.buckets[level as usize].pop() {
                    let lx = (packed & 0x1F) as usize;
                    let lz = ((packed >> 5) & 0x1F) as usize;
                    let ly = ((packed >> 10) & 0xFFF) as usize;
                    let skip_dir = packed >> 22;
                    let idx = ly * SKY_PLANE + lz * SKY_DIM + lx;
                    if self.grid[idx] != level {
                        continue;
                    }

                    let neighbors: [(u32, bool, usize, usize, usize, usize); 6] = [
                        (
                            DIR_WEST,
                            lx > 0,
                            idx.wrapping_sub(1),
                            lx.wrapping_sub(1),
                            ly,
                            lz,
                        ),
                        (DIR_EAST, lx + 1 < SKY_DIM, idx + 1, lx + 1, ly, lz),
                        (
                            DIR_NORTH,
                            lz > 0,
                            idx.wrapping_sub(SKY_DIM),
                            lx,
                            ly,
                            lz.wrapping_sub(1),
                        ),
                        (DIR_SOUTH, lz + 1 < SKY_DIM, idx + SKY_DIM, lx, ly, lz + 1),
                        (
                            DIR_DOWN,
                            ly > 0,
                            idx.wrapping_sub(SKY_PLANE),
                            lx,
                            ly.wrapping_sub(1),
                            lz,
                        ),
                        (DIR_UP, ly + 1 < active_h, idx + SKY_PLANE, lx, ly + 1, lz),
                    ];

                    for (dir, in_bounds, n_idx, nlx, nly, nlz) in neighbors {
                        if !in_bounds || dir == skip_dir {
                            continue;
                        }
                        let max_possible = if level == 15 && dir == DIR_DOWN {
                            15
                        } else {
                            level - 1
                        };
                        if self.grid[n_idx] >= max_possible {
                            continue;
                        }
                        let rel_x = rel_x_lut[nlx];
                        let rel_z = rel_z_lut[nlz];
                        if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                            continue;
                        }
                        let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                        let state_id = block_view.get_block(
                            chunk_idx,
                            local_x_lut[nlx],
                            bottom_y + nly as i32,
                            local_z_lut[nlz],
                        );
                        let op = unpack_eff_opacity(lookup_props(props_lut, state_id));
                        let new_l = if level == 15 && dir == DIR_DOWN && op == 0 {
                            15
                        } else {
                            level.saturating_sub(op.max(1))
                        };
                        if new_l > self.grid[n_idx] {
                            self.grid[n_idx] = new_l;
                            if nly < min_lit_ly {
                                min_lit_ly = nly;
                            }
                            if new_l > 1 {
                                self.buckets[new_l as usize].push(pack_sky(nlx, nlz, nly, dir ^ 1));
                            }
                        }
                    }
                }
            }
        }

        // Phase 4: Bulk-pack center chunk sections (skipping guaranteed-dark sections below
        // `min_lit_sec` and guaranteed-sky sections above `pack_secs` in O(1)) and write back
        // modified 1-block neighbor rim cells.
        let min_lit_sec = (min_lit_ly >> 4).min(active_secs);
        for (rcx_off, x_range) in [(-1, 0..1usize), (0, 1..17usize), (1, 17..18usize)] {
            let rel_x = (center_x + rcx_off) - cache_x;
            if rel_x < 0 || rel_x >= cache_size {
                continue;
            }
            for (rcz_off, z_range) in [(-1, 0..1usize), (0, 1..17usize), (1, 17..18usize)] {
                let rel_z = (center_z + rcz_off) - cache_z;
                if rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                let is_center = rcx_off == 0 && rcz_off == 0;

                if is_center {
                    match &mut cache.chunks[chunk_idx] {
                        Chunk::Proto(c) => {
                            let sky_len = c.light.sky_light.len();
                            let pack_secs = (max_center_top_sec + 1).min(active_secs).min(sky_len);
                            let pack_start = min_lit_sec.min(pack_secs);
                            for sec in 0..pack_start {
                                c.light.sky_light[sec].fill(0);
                            }
                            for sec in pack_start..pack_secs {
                                c.light.sky_light[sec].pack_from_strided_grid(
                                    &self.grid,
                                    sec * 16 * SKY_PLANE + SKY_DIM + 1,
                                    SKY_DIM,
                                    SKY_PLANE,
                                );
                            }
                            for sec in pack_secs..sky_len {
                                c.light.sky_light[sec].fill(15);
                            }
                        }
                        Chunk::Level(lvl) => {
                            {
                                let mut light_lock = lvl
                                    .light_engine
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let sky_len = light_lock.sky_light.len();
                                let pack_secs =
                                    (max_center_top_sec + 1).min(active_secs).min(sky_len);
                                let pack_start = min_lit_sec.min(pack_secs);
                                for sec in 0..pack_start {
                                    light_lock.sky_light[sec].fill(0);
                                }
                                for sec in pack_start..pack_secs {
                                    light_lock.sky_light[sec].pack_from_strided_grid(
                                        &self.grid,
                                        sec * 16 * SKY_PLANE + SKY_DIM + 1,
                                        SKY_DIM,
                                        SKY_PLANE,
                                    );
                                }
                                for sec in pack_secs..sky_len {
                                    light_lock.sky_light[sec].fill(15);
                                }
                            }
                            lvl.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                } else {
                    match &mut cache.chunks[chunk_idx] {
                        Chunk::Proto(c) => {
                            // Unlit neighbor ProtoChunks will compute their own full 16x16 sky
                            // light from scratch (including our 1-block border) when they reach
                            // StagedChunkEnum::Lighting; avoid allocating dead 2 KiB Full arrays.
                            if c.stage < crate::chunk_system::chunk_state::StagedChunkEnum::Lighting
                            {
                                continue;
                            }
                            let secs = active_secs.min(c.light.sky_light.len());
                            for sec in min_lit_sec.min(secs)..secs {
                                let container = &mut c.light.sky_light[sec];
                                let base_ly = sec * 16;
                                for sy in 0..16 {
                                    let plane = (base_ly + sy) * SKY_PLANE;
                                    for lz in z_range.clone() {
                                        let row = plane + lz * SKY_DIM;
                                        let local_z = local_z_lut[lz];
                                        for lx in x_range.clone() {
                                            let val = self.grid[row + lx];
                                            let local_x = local_x_lut[lx];
                                            if val != container.get(local_x, sy, local_z) {
                                                container.set(local_x, sy, local_z, val);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Chunk::Level(lvl) => {
                            let mut modified = false;
                            {
                                let mut light_lock = lvl
                                    .light_engine
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let secs = active_secs.min(light_lock.sky_light.len());
                                for sec in min_lit_sec.min(secs)..secs {
                                    let container = &mut light_lock.sky_light[sec];
                                    let base_ly = sec * 16;
                                    for sy in 0..16 {
                                        let plane = (base_ly + sy) * SKY_PLANE;
                                        for lz in z_range.clone() {
                                            let row = plane + lz * SKY_DIM;
                                            let local_z = local_z_lut[lz];
                                            for lx in x_range.clone() {
                                                let val = self.grid[row + lx];
                                                let local_x = local_x_lut[lx];
                                                if val != container.get(local_x, sy, local_z) {
                                                    container.set(local_x, sy, local_z, val);
                                                    modified = true;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if modified {
                                lvl.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }
    }
}

pub struct LightEngine {
    block_light: BlockLightPropagator,
    sky_light: SkyLightPropagator,
}

impl LightEngine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            block_light: BlockLightPropagator::new(),
            sky_light: SkyLightPropagator::new(),
        }
    }

    pub fn initialize_light(
        &mut self,
        cache: &mut Cache,
        config: &LightingEngineConfig,
        has_skylight: bool,
    ) {
        if *config != LightingEngineConfig::Default {
            return;
        }

        let should_skip = {
            let center_chunk = cache.get_center_chunk();
            center_chunk.stage >= crate::chunk_system::chunk_state::StagedChunkEnum::Lighting
        };
        if should_skip {
            return;
        }

        if has_skylight {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::LightWorldgenSky);
            self.sky_light.convert_light(cache);
        } else {
            for section in &mut cache.get_center_chunk_mut().light.sky_light {
                *section = LightContainer::new_empty(0);
            }
        }
        {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::LightWorldgenBlock);
            self.block_light.propagate_light(cache);
        };

        self.block_light.clear();
        self.sky_light.clear();
    }

    pub fn update_block_light(
        &mut self,
        cache: &mut Cache,
        pos: BlockPos,
        old_luminance: u8,
        new_luminance: u8,
    ) {
        if old_luminance > new_luminance {
            let current_light = get_block_light(cache, pos);
            if current_light > 0 {
                self.block_light
                    .decrease_queue
                    .push_back((pos, current_light));
                set_block_light(cache, pos, 0);
            }
        }

        if new_luminance > 0 {
            set_block_light(cache, pos, new_luminance);
            if self
                .block_light
                .visited
                .test_and_set(pos.0.x, pos.0.y, pos.0.z)
            {
                self.block_light.queue.push_back(PropagationEntry {
                    pos,
                    skip_direction: None,
                });
            }
        }
    }

    pub fn run_light_updates(&mut self, cache: &mut Cache) {
        if !self.block_light.decrease_queue.is_empty() {
            self.block_light.process_decrease_queue(cache);
        }
        if !self.block_light.queue.is_empty() {
            self.block_light.propagate(cache);
            self.block_light.visited.clear();
        }
        if !self.sky_light.decrease_queue.is_empty() {
            self.sky_light.process_decrease_queue(cache);
        }
        if !self.sky_light.queue.is_empty() {
            self.sky_light.propagate(cache);
            self.sky_light.visited.clear();
        }
    }

    /// Checks if a block state has an empty shape for light occlusion, matching vanilla `LightEngine.isEmptyShape`.
    #[inline]
    #[must_use]
    pub const fn is_empty_shape(state: &BlockState) -> bool {
        !state.can_occlude()
    }

    /// Checks if two block states have different light properties, matching vanilla `LightEngine.hasDifferentLightProperties`.
    #[inline]
    #[must_use]
    pub fn has_different_light_properties(old_state: &BlockState, new_state: &BlockState) -> bool {
        if std::ptr::eq(old_state, new_state) || old_state.id == new_state.id {
            return false;
        }

        old_state.opacity != new_state.opacity
            || old_state.luminance != new_state.luminance
            || old_state.can_occlude() != new_state.can_occlude()
    }

    /// Returns the minimum light dampening for this block state, matching vanilla `LightEngine.getOpacity`.
    #[inline]
    #[must_use]
    pub const fn get_opacity(state: &BlockState) -> u8 {
        if state.opacity > 1 { state.opacity } else { 1 }
    }

    /// Calculates the light dampening between two blocks, matching vanilla `LightEngine.getLightDampeningInto`.
    #[inline]
    #[must_use]
    pub const fn get_light_dampening_into(
        from_state: &BlockState,
        to_state: &BlockState,
        _direction: BlockDirection,
        simple_opacity: u8,
    ) -> u8 {
        let from_empty = Self::is_empty_shape(from_state);
        let to_empty = Self::is_empty_shape(to_state);
        if from_empty && to_empty {
            return simple_opacity;
        }
        if to_state.can_occlude() && to_state.is_solid_render() {
            return 16;
        }
        simple_opacity
    }
}

impl Default for LightEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::format::LightContainer;
    use crate::chunk_system::{Cache, Chunk, StagedChunkEnum};
    use crate::generation::get_world_gen;
    use crate::lighting::props::{
        META_BLOCKS_SKY, light_meta, light_props, unpack_eff_opacity, unpack_luminance,
    };
    use pumpkin_config::lighting::LightingEngineConfig;
    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::world_seed::Seed;

    #[test]
    fn light_props_lut_matches_all_block_states() {
        for raw in 0..BlockStateId::COUNT {
            let id = BlockStateId::new(raw).expect("valid state id");
            let state = id.to_state();
            let packed = light_props(id);
            let meta = light_meta(id);
            let expected_eff_op = if state.can_occlude() {
                state.opacity.clamp(1, 15)
            } else {
                state.opacity.min(15)
            };
            assert_eq!(unpack_luminance(packed), state.luminance.min(15));
            assert_eq!(unpack_eff_opacity(packed), expected_eff_op);
            assert_eq!(
                (meta & META_BLOCKS_SKY) != 0,
                expected_eff_op >= 15 || state.is_solid_render()
            );
        }
    }

    fn make_flat_proto_cache(dimension: Dimension) -> Cache {
        let world_gen = get_world_gen(Seed(1), dimension, false, Vec::new(), String::new());
        let mut cache = Cache::new(-1, -1, 3);
        for x in -1..=1 {
            for z in -1..=1 {
                let mut proto = Box::new(ProtoChunk::new(x, z, &world_gen));
                proto.stage = StagedChunkEnum::Features;
                cache.chunks.push(Chunk::Proto(proto));
            }
        }
        cache
    }

    #[test]
    fn sky_light_overhang_compacts_uniform_sections_and_bleeds_horizontally() {
        let mut cache = make_flat_proto_cache(Dimension::OVERWORLD);
        // Floor at y = 0, overhang roof at y = 4 over x in 4..12, z in 4..12.
        {
            let center = cache.chunks[4].get_proto_chunk_mut();
            for x in 0..16 {
                for z in 0..16 {
                    center.set_block_state(x, 0, z, Block::STONE.default_state);
                }
            }
            for x in 4..12 {
                for z in 4..12 {
                    center.set_block_state(x, 4, z, Block::STONE.default_state);
                }
            }
        }

        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, true);

        // Open sky outside overhang
        assert_eq!(get_sky_light(&cache, BlockPos::new(2, 2, 8)), 15);
        // Just inside overhang (x = 4, 1 block from open air at x = 3): 14
        assert_eq!(get_sky_light(&cache, BlockPos::new(4, 2, 8)), 14);
        // Deeper inside overhang (x = 5 -> 13, x = 6 -> 12, x = 7 -> 11)
        assert_eq!(get_sky_light(&cache, BlockPos::new(5, 2, 8)), 13);
        assert_eq!(get_sky_light(&cache, BlockPos::new(6, 2, 8)), 12);
        assert_eq!(get_sky_light(&cache, BlockPos::new(7, 2, 8)), 11);
        // Solid roof block itself is 0
        assert_eq!(get_sky_light(&cache, BlockPos::new(7, 4, 8)), 0);

        // Sections strictly above y = 15 must be compacted to Empty(15) (zero 2 KiB Full alloc).
        let center = cache.chunks[4].get_proto_chunk();
        let top_sec = ((16 - i32::from(center.bottom_y())) >> 4) as usize;
        for sec in top_sec..center.light.sky_light.len() {
            assert!(
                matches!(center.light.sky_light[sec], LightContainer::Empty(15)),
                "section {sec} should be Empty(15), got {:?}",
                center.light.sky_light[sec]
            );
        }
        // Dark chunk has zero block-light Full allocations.
        assert!(
            center
                .light
                .block_light
                .iter()
                .all(|s| matches!(s, LightContainer::Empty(0)))
        );
    }

    #[test]
    fn block_light_propagates_across_chunk_border_and_respects_walls() {
        let mut cache = make_flat_proto_cache(Dimension::OVERWORLD);
        // Place glowstone (luminance 15) at x = 14, y = 10, z = 8 (2 blocks from East border)
        // and a solid stone wall at x = 12, y = 9..=11, z = 7..=9.
        {
            let center = cache.chunks[4].get_proto_chunk_mut();
            center.set_block_state(14, 10, 8, Block::GLOWSTONE.default_state);
            for y in 9..=11 {
                for z in 7..=9 {
                    center.set_block_state(12, y, z, Block::STONE.default_state);
                }
            }
        }

        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, false);

        assert_eq!(get_block_light(&cache, BlockPos::new(14, 10, 8)), 15);
        assert_eq!(get_block_light(&cache, BlockPos::new(15, 10, 8)), 14);
        // Across the chunk border into East neighbor (x = 16 -> 13, x = 17 -> 12)
        assert_eq!(get_block_light(&cache, BlockPos::new(16, 10, 8)), 13);
        assert_eq!(get_block_light(&cache, BlockPos::new(17, 10, 8)), 12);
        // Solid stone wall at x = 12 blocks direct light (0 inside stone)
        assert_eq!(get_block_light(&cache, BlockPos::new(12, 10, 8)), 0);
    }

    #[test]
    fn block_light_multi_height_emitters_keep_middle_sections_empty() {
        let mut cache = make_flat_proto_cache(Dimension::OVERWORLD);
        // Deep lava at y = -54 (sec 0) and high glowstone at y = 100 (sec 10), separated by
        // 8+ empty sections that must remain `LightContainer::Empty(0)` without allocation.
        let center = cache.chunks[4].get_proto_chunk_mut();
        center.set_block_state(8, -54, 8, Block::LAVA.default_state);
        center.set_block_state(8, 100, 8, Block::GLOWSTONE.default_state);

        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, false);

        assert_eq!(get_block_light(&cache, BlockPos::new(8, -54, 8)), 15);
        assert_eq!(get_block_light(&cache, BlockPos::new(10, -54, 8)), 13);
        assert_eq!(get_block_light(&cache, BlockPos::new(8, 100, 8)), 15);
        assert_eq!(get_block_light(&cache, BlockPos::new(8, 103, 8)), 12);

        let center = cache.chunks[4].get_proto_chunk();
        // Sections 2..=8 (y = -32..79) are strictly outside the 14-block reach of both emitters.
        for sec in 2..=8 {
            assert!(
                matches!(center.light.block_light[sec], LightContainer::Empty(0)),
                "untouched middle section {sec} should remain Empty(0), got {:?}",
                center.light.block_light[sec]
            );
        }
    }
}
