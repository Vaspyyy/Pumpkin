//! Exact `ReTerraForged` 0.0.36 2D `Tile` pipeline:
//! Hydraulic droplet `Erosion` -> `Smoothing` -> `Steepness` -> `BeachDetect`
//! -> `NoiseCorrection` -> `SteepShores`, backed by a sharded concurrent `TileCache`.

use std::sync::{Arc, OnceLock, RwLock};

use crate::cell::{Cell, ControlPoints, FxHashMap, Levels, TerrainType, pack_pos};
use crate::noise::{clamp, lerp, map, round, seed_pair};
use crate::preset::{ErosionSettings, SmoothingSettings};

/// `1 << TILE_FACTOR` chunks per tile side = 8x8 chunks = 128x128 interior blocks.
pub const TILE_FACTOR: u32 = 3;
pub const TILE_CHUNKS: i32 = 1 << TILE_FACTOR; // 8
pub const TILE_BLOCKS: usize = (TILE_CHUNKS as usize) << 4; // 128
pub const TILE_MASK: usize = TILE_BLOCKS - 1;
/// 1-chunk (16-block) border on all 4 sides matches `clamp(dropletLifetime / 16, 1, 2) = 1`.
pub const BORDER_CHUNKS: i32 = 1;
pub const BORDER_BLOCKS: usize = (BORDER_CHUNKS as usize) << 4; // 16
pub const TILE_TOTAL: usize = TILE_BLOCKS + 2 * BORDER_BLOCKS; // 160
pub const TILE_TOTAL_CHUNKS: i32 = TILE_CHUNKS + 2 * BORDER_CHUNKS; // 10
pub const TILE_ARRAY_SIZE: usize = TILE_TOTAL * TILE_TOTAL; // 25,600

const TILE_CACHE_SHARDS: usize = 64;
const MAX_TILES_PER_SHARD: usize = 48; // 64 * 48 = 3,072 tiles cached (~7.5 GB worst-case on 64 GB RAM)

/// Exact `SplitMix64` `FastRandom` used by `ReTerraForged` `Erosion.java`.
struct FastRandom {
    seed: i64,
    gamma: i64,
}

impl FastRandom {
    const fn new() -> Self {
        Self { seed: 0, gamma: 0 }
    }

    #[inline]
    const fn seed(&mut self, chunk_seed: i64, iter_seed: i64) {
        self.seed = chunk_seed;
        self.gamma = mix_gamma(iter_seed);
    }

    #[inline]
    const fn next_int_16(&mut self) -> i32 {
        self.seed = self.seed.wrapping_add(self.gamma);
        mix32(self.seed) & 15
    }
}

#[inline]
const fn mix32(mut z: i64) -> i32 {
    z = (z ^ ((z as u64) >> 33) as i64).wrapping_mul(0x62a9_d9ed_7997_05f5u64 as i64);
    (((z ^ ((z as u64) >> 28) as i64).wrapping_mul(0xcb24_d0a5_c88c_35b3u64 as i64) as u64) >> 32)
        as i32
}

#[inline]
const fn mix_gamma(mut z: i64) -> i64 {
    z = (z ^ ((z as u64) >> 33) as i64).wrapping_mul(0xff51_afd7_ed55_8ccdu64 as i64);
    z = (z ^ ((z as u64) >> 33) as i64).wrapping_mul(0xc4ce_b9fe_1a85_ec53u64 as i64);
    z = (z ^ ((z as u64) >> 33) as i64) | 1;
    let n = (z ^ ((z as u64) >> 1) as i64).count_ones();
    if n < 24 {
        z ^ (0xaaaa_aaaa_aaaa_aaaau64 as i64)
    } else {
        z
    }
}

/// Linear range modifier (`Modifier.range(min, max)`).
#[derive(Clone, Copy)]
struct RangeModifier {
    min: f32,
    max: f32,
    range: f32,
    invert: bool,
}

impl RangeModifier {
    fn new(min: f32, max: f32, invert: bool) -> Self {
        Self {
            min,
            max,
            range: (max - min).max(1e-6),
            invert,
        }
    }

    #[inline]
    fn value(&self, v: f32) -> f32 {
        let m = if v <= self.min {
            0.0
        } else if v >= self.max {
            1.0
        } else {
            (v - self.min) / self.range
        };
        if self.invert { 1.0 - m } else { m }
    }
}

#[inline]
fn modifier_strength(cell: &Cell) -> f32 {
    let mut s = 1.0f32;
    let em = cell.terrain.erosion_modifier();
    if (em - 1.0).abs() > 1e-6 {
        let a = map(cell.terrain_region_edge, 0.0, 0.15, 0.15);
        s = lerp(1.0, em, a);
    }
    if cell.river_mask < 0.1 {
        s *= map(cell.river_mask, 0.002, 0.1, 0.098);
    }
    s
}

/// Precomputed radius-4 cone erosion brush for every cell of a `TILE_TOTAL x TILE_TOTAL` tile.
struct ErosionBrush {
    /// Flattened `(node_offset_from_0, weight)` per interior brush cell (max 49 entries).
    interior_offsets: Vec<(isize, f32)>,
}

impl ErosionBrush {
    fn new() -> Self {
        const RADIUS: isize = 4;
        let mut raw = Vec::with_capacity(49);
        let mut weight_sum = 0.0f32;
        for dy in -RADIUS..=RADIUS {
            for dx in -RADIUS..=RADIUS {
                let sq = (dx * dx + dy * dy) as f32;
                if sq < (RADIUS * RADIUS) as f32 {
                    let w = 1.0 - sq.sqrt() / RADIUS as f32;
                    weight_sum += w;
                    raw.push((dy * TILE_TOTAL as isize + dx, w));
                }
            }
        }
        for (_, w) in &mut raw {
            *w /= weight_sum;
        }
        Self {
            interior_offsets: raw,
        }
    }
}

/// Precomputed smoothing kernel (`Smoothing.java`).
struct SmoothingKernel {
    radius: usize,
    offsets: Vec<(isize, f32)>,
    weight_sum: f32,
}

impl SmoothingKernel {
    fn new(smoothing_radius: f32) -> Self {
        let radius = round(smoothing_radius + 0.5).max(1) as isize;
        let r2 = smoothing_radius * smoothing_radius;
        let mut offsets = Vec::new();
        let mut weight_sum = 0.0f32;
        for dz in -radius..=radius {
            for dx in -radius..=radius {
                let d2 = (dx * dx + dz * dz) as f32;
                if d2 <= r2 {
                    let w = 1.0 - d2 / r2;
                    weight_sum += w;
                    offsets.push((dz * TILE_TOTAL as isize + dx, w));
                }
            }
        }
        Self {
            radius: radius as usize,
            offsets,
            weight_sum: weight_sum.max(1e-6),
        }
    }
}

/// Complete post-filtered `ReTerraForged` 128x128 tile (+ 16-block border).
pub struct Tile {
    pub tile_x: i32,
    pub tile_z: i32,
    cells: Box<[Cell]>,
}

impl Tile {
    #[inline]
    #[must_use]
    pub fn lookup(&self, block_x: i32, block_z: i32) -> &Cell {
        let lx = BORDER_BLOCKS + ((block_x as usize) & TILE_MASK);
        let lz = BORDER_BLOCKS + ((block_z as usize) & TILE_MASK);
        &self.cells[lz * TILE_TOTAL + lx]
    }
}

/// Configured tile filter runner (`WorldFilters.java`).
pub struct WorldFilters {
    erosion_seed: i32,
    erosion: ErosionSettings,
    min_capacity: f32,
    erosion_mod: RangeModifier,
    erosion_brush: ErosionBrush,
    smoothing: SmoothingSettings,
    smoothing_mod: RangeModifier,
    smoothing_kernel: SmoothingKernel,
    control_points: ControlPoints,
    levels: Levels,
}

impl WorldFilters {
    #[must_use]
    pub fn new(
        root_seed: i32,
        erosion: ErosionSettings,
        smoothing: SmoothingSettings,
        control_points: ControlPoints,
        levels: Levels,
    ) -> Self {
        let min_capacity = if erosion.legacy_min_capacity {
            0.01
        } else {
            0.01 * (erosion.droplet_velocity * erosion.droplet_volume / 0.36).min(1.0)
        };
        Self {
            erosion_seed: root_seed.wrapping_add(12768),
            erosion,
            min_capacity,
            erosion_mod: RangeModifier::new(levels.ground, levels.ground(15), false),
            erosion_brush: ErosionBrush::new(),
            smoothing,
            smoothing_mod: RangeModifier::new(levels.ground(1), levels.ground(120), true),
            smoothing_kernel: SmoothingKernel::new(smoothing.smoothing_radius),
            control_points,
            levels,
        }
    }

    /// Runs the full `ReTerraForged` filter pipeline on a populated `TILE_TOTAL x TILE_TOTAL` tile.
    pub fn apply_all(&self, tile_x: i32, tile_z: i32, cells: &mut [Cell]) {
        if self.erosion.droplets_per_chunk > 0 {
            self.apply_erosion(tile_x, tile_z, cells);
        }
        if self.smoothing.iterations > 0 {
            self.apply_smoothing(cells);
        }
        self.apply_steepness(cells);
        self.apply_beach_detect(cells);
        self.apply_noise_correction(cells);
        self.apply_steep_shores(cells);
    }

    #[expect(clippy::too_many_lines)]
    fn apply_erosion(&self, tile_x: i32, tile_z: i32, cells: &mut [Cell]) {
        const INERTIA: f32 = 0.05;
        const INV_INERTIA: f32 = 1.0 - INERTIA;
        const CAPACITY_FACTOR: f32 = 4.0;
        const GRAVITY: f32 = 3.0;
        const EVAPORATE: f32 = 0.99;

        let mut height = vec![0.0f32; TILE_ARRAY_SIZE];
        let mut sediment_map = vec![0.0f32; TILE_ARRAY_SIZE];
        let mut height_erosion = vec![0.0f32; TILE_ARRAY_SIZE];
        let mut strength = vec![0.0f32; TILE_ARRAY_SIZE];

        for i in 0..TILE_ARRAY_SIZE {
            let c = &cells[i];
            height[i] = c.height;
            sediment_map[i] = c.sediment;
            height_erosion[i] = c.height_eroded;
            strength[i] = if c.erosion_mask {
                0.0
            } else {
                modifier_strength(c)
            };
        }

        let tile_chunk_x = tile_x << TILE_FACTOR;
        let tile_chunk_z = tile_z << TILE_FACTOR;
        let max_pos = (TILE_TOTAL - 2) as f32;
        let mut rng = FastRandom::new();

        for iter in 0..self.erosion.droplets_per_chunk {
            let iter_seed = seed_pair(self.erosion_seed, iter);
            for cz in 0..TILE_TOTAL_CHUNKS {
                let seed_z = tile_chunk_z + cz - BORDER_CHUNKS;
                for cx in 0..TILE_TOTAL_CHUNKS {
                    let seed_x = tile_chunk_x + cx - BORDER_CHUNKS;
                    let chunk_seed = seed_pair(seed_x, seed_z);
                    rng.seed(chunk_seed, iter_seed);

                    let mut pos_x = clamp(((cx << 4) + rng.next_int_16()) as f32, 1.0, max_pos);
                    let mut pos_y = clamp(((cz << 4) + rng.next_int_16()) as f32, 1.0, max_pos);
                    let mut dir_x = 0.0f32;
                    let mut dir_y = 0.0f32;
                    let mut sediment = 0.0f32;
                    let mut speed = self.erosion.droplet_velocity;
                    let mut water = self.erosion.droplet_volume;

                    for _ in 0..self.erosion.droplet_lifetime {
                        let node_x = pos_x as usize;
                        let node_y = pos_y as usize;
                        let droplet_idx = node_y * TILE_TOTAL + node_x;
                        let off_x = pos_x - node_x as f32;
                        let off_y = pos_y - node_y as f32;

                        // Bilinear height & gradient at current droplet position
                        let h_nw = height[droplet_idx];
                        let h_ne = height[droplet_idx + 1];
                        let h_sw = height[droplet_idx + TILE_TOTAL];
                        let h_se = height[droplet_idx + TILE_TOTAL + 1];

                        let grad_x = (h_ne - h_nw) * (1.0 - off_y) + (h_se - h_sw) * off_y;
                        let grad_y = (h_sw - h_nw) * (1.0 - off_x) + (h_se - h_ne) * off_x;
                        let cur_h = h_nw * (1.0 - off_x) * (1.0 - off_y)
                            + h_ne * off_x * (1.0 - off_y)
                            + h_sw * (1.0 - off_x) * off_y
                            + h_se * off_x * off_y;

                        dir_x = dir_x * INERTIA - grad_x * INV_INERTIA;
                        dir_y = dir_y * INERTIA - grad_y * INV_INERTIA;
                        let len = dir_x.hypot(dir_y);
                        if len.is_finite() && len != 0.0 {
                            dir_x /= len;
                            dir_y /= len;
                        }

                        pos_x += dir_x;
                        pos_y += dir_y;
                        if (dir_x == 0.0 && dir_y == 0.0)
                            || pos_x < 0.0
                            || pos_x >= (TILE_TOTAL - 1) as f32
                            || pos_y < 0.0
                            || pos_y >= (TILE_TOTAL - 1) as f32
                        {
                            break;
                        }

                        let nx = pos_x as usize;
                        let ny = pos_y as usize;
                        let nfx = pos_x - nx as f32;
                        let nfy = pos_y - ny as f32;
                        let n_idx = ny * TILE_TOTAL + nx;
                        let new_h = height[n_idx] * (1.0 - nfx) * (1.0 - nfy)
                            + height[n_idx + 1] * nfx * (1.0 - nfy)
                            + height[n_idx + TILE_TOTAL] * (1.0 - nfx) * nfy
                            + height[n_idx + TILE_TOTAL + 1] * nfx * nfy;

                        let delta_h = new_h - cur_h;
                        let capacity =
                            (-delta_h * speed * water * CAPACITY_FACTOR).max(self.min_capacity);

                        if sediment > capacity || delta_h > 0.0 {
                            let deposit = if delta_h > 0.0 {
                                delta_h.min(sediment)
                            } else {
                                (sediment - capacity) * self.erosion.deposit_rate
                            };
                            sediment -= deposit;

                            let corners = [
                                (droplet_idx, deposit * (1.0 - off_x) * (1.0 - off_y)),
                                (droplet_idx + 1, deposit * off_x * (1.0 - off_y)),
                                (droplet_idx + TILE_TOTAL, deposit * (1.0 - off_x) * off_y),
                                (droplet_idx + TILE_TOTAL + 1, deposit * off_x * off_y),
                            ];
                            for (idx, amt) in corners {
                                let s = strength[idx];
                                if s > 0.0 {
                                    let change = self.erosion_mod.value(height[idx]) * s * amt;
                                    height[idx] += change;
                                    sediment_map[idx] += change;
                                }
                            }
                        } else {
                            let erode_amt =
                                ((capacity - sediment) * self.erosion.erosion_rate).min(-delta_h);
                            if (4..TILE_TOTAL - 4).contains(&node_x)
                                && (4..TILE_TOTAL - 4).contains(&node_y)
                            {
                                for &(rel, w) in &self.erosion_brush.interior_offsets {
                                    let idx = (droplet_idx as isize + rel) as usize;
                                    let delta_sed = height[idx].min(erode_amt * w);
                                    let s = strength[idx];
                                    if s > 0.0 {
                                        let change =
                                            self.erosion_mod.value(height[idx]) * s * delta_sed;
                                        height[idx] -= change;
                                        height_erosion[idx] -= change;
                                    }
                                    sediment += delta_sed;
                                }
                            } else {
                                // Clipped brush near tile edges
                                let mut w_sum = 0.0f32;
                                let mut local_pts = [(0usize, 0.0f32); 49];
                                let mut count = 0usize;
                                for dy in -4..=4isize {
                                    let by = node_y as isize + dy;
                                    if by < 0 || by >= TILE_TOTAL as isize {
                                        continue;
                                    }
                                    for dx in -4..=4isize {
                                        let bx = node_x as isize + dx;
                                        if bx < 0 || bx >= TILE_TOTAL as isize {
                                            continue;
                                        }
                                        let sq = (dx * dx + dy * dy) as f32;
                                        if sq < 16.0 {
                                            let w = 1.0 - sq.sqrt() * 0.25;
                                            w_sum += w;
                                            local_pts[count] =
                                                (by as usize * TILE_TOTAL + bx as usize, w);
                                            count += 1;
                                        }
                                    }
                                }
                                if w_sum > 0.0 {
                                    let inv_w = 1.0 / w_sum;
                                    for &(idx, w) in &local_pts[..count] {
                                        let delta_sed = height[idx].min(erode_amt * w * inv_w);
                                        let s = strength[idx];
                                        if s > 0.0 {
                                            let change =
                                                self.erosion_mod.value(height[idx]) * s * delta_sed;
                                            height[idx] -= change;
                                            height_erosion[idx] -= change;
                                        }
                                        sediment += delta_sed;
                                    }
                                }
                            }
                        }

                        let next_speed_sq = speed * speed + delta_h * GRAVITY;
                        speed = if next_speed_sq > 0.0 {
                            next_speed_sq.sqrt()
                        } else {
                            0.0
                        };
                        water *= EVAPORATE;
                    }
                }
            }
        }

        for i in 0..TILE_ARRAY_SIZE {
            cells[i].height = height[i];
            cells[i].sediment = sediment_map[i];
            cells[i].height_eroded = height_erosion[i];
        }
    }

    fn apply_smoothing(&self, cells: &mut [Cell]) {
        let mut height = vec![0.0f32; TILE_ARRAY_SIZE];
        let r = self.smoothing_kernel.radius;
        let inv_w = 1.0 / self.smoothing_kernel.weight_sum;

        for _ in 0..self.smoothing.iterations {
            for i in 0..TILE_ARRAY_SIZE {
                height[i] = cells[i].height;
            }
            for z in r..(TILE_TOTAL - r) {
                let row = z * TILE_TOTAL;
                for x in r..(TILE_TOTAL - r) {
                    let idx = row + x;
                    let cell = &cells[idx];
                    if cell.erosion_mask {
                        continue;
                    }
                    let mut sum = 0.0f32;
                    for &(off, w) in &self.smoothing_kernel.offsets {
                        sum += height[(idx as isize + off) as usize] * w;
                    }
                    let avg = sum * inv_w;
                    let dif = height[idx] - avg;
                    height[idx] -= self.smoothing_mod.value(height[idx])
                        * modifier_strength(cell)
                        * (dif * self.smoothing.smoothing_rate);
                }
            }
            for i in 0..TILE_ARRAY_SIZE {
                cells[i].height = height[i];
            }
        }
    }

    fn apply_steepness(&self, cells: &mut [Cell]) {
        const SCALER: f32 = 10.0;
        let water = self.levels.water;
        let mut gradients = vec![0.0f32; TILE_ARRAY_SIZE];

        for cz in 0..TILE_TOTAL {
            for cx in 0..TILE_TOTAL {
                let center_h = cells[cz * TILE_TOTAL + cx].height;
                let mut total_dif = 0.0f32;
                for dz in -1..=2isize {
                    let nz = cz as isize + dz;
                    if nz < 0 || nz >= TILE_TOTAL as isize {
                        continue;
                    }
                    let nrow = nz as usize * TILE_TOTAL;
                    for dx in -1..=2isize {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nx = cx as isize + dx;
                        if nx < 0 || nx >= TILE_TOTAL as isize {
                            continue;
                        }
                        let nh = cells[nrow + nx as usize].height.max(water);
                        total_dif += (center_h - nh).abs();
                    }
                }
                gradients[cz * TILE_TOTAL + cx] = (total_dif * SCALER).min(1.0);
            }
        }
        for i in 0..TILE_ARRAY_SIZE {
            cells[i].gradient = gradients[i];
        }
    }

    fn apply_beach_detect(&self, cells: &mut [Cell]) {
        let beach_cp = self.control_points.beach;
        for c in cells.iter_mut() {
            if c.terrain.is_coast() && !c.terrain.is_wetland() && c.continent_edge < beach_cp {
                c.terrain = TerrainType::Beach;
            }
        }
    }

    fn apply_noise_correction(&self, cells: &mut [Cell]) {
        let water = self.levels.water;
        let mut z = 0usize;
        while z + 4 <= TILE_TOTAL {
            let mut x = 0usize;
            while x + 4 <= TILE_TOTAL {
                let mut has_beach = false;
                'scan: for dz in 0..4 {
                    let row = (z + dz) * TILE_TOTAL;
                    for dx in 0..4 {
                        let c = &cells[row + x + dx];
                        if c.terrain == TerrainType::Beach
                            || (c.terrain.is_ocean() && c.height > water)
                        {
                            has_beach = true;
                            break 'scan;
                        }
                    }
                }
                if has_beach {
                    for dz in 0..4 {
                        let row = (z + dz) * TILE_TOTAL;
                        for dx in 0..4 {
                            cells[row + x + dx].terrain = TerrainType::Beach;
                        }
                    }
                }
                x += 4;
            }
            z += 4;
        }
    }

    fn apply_steep_shores(&self, cells: &mut [Cell]) {
        const NEAR: usize = 8;
        let rise = self.levels.scale_f32(6);
        let water = self.levels.water;
        let shore_cap = self.levels.water(5);

        let heights: Vec<f32> = cells.iter().map(|c| c.height).collect();
        for z in 0..TILE_TOTAL {
            let row = z * TILE_TOTAL;
            for x in 0..TILE_TOTAL {
                let idx = row + x;
                let c = &mut cells[idx];
                if c.terrain == TerrainType::Beach && c.height + c.beach_noise < shore_cap {
                    let limit = c.height.max(water) + rise;
                    let steep = (x + NEAR < TILE_TOTAL && heights[idx + NEAR] >= limit)
                        || (x >= NEAR && heights[idx - NEAR] >= limit)
                        || (z + NEAR < TILE_TOTAL && heights[(z + NEAR) * TILE_TOTAL + x] >= limit)
                        || (z >= NEAR && heights[(z - NEAR) * TILE_TOTAL + x] >= limit);
                    if steep {
                        c.erosion = -0.89;
                        c.weirdness = -0.333_333_34;
                    }
                }
            }
        }
    }
}

type TileSlot = Arc<OnceLock<Arc<Tile>>>;

/// Sharded single-flight concurrent `TileCache`.
///
/// Deduplicates concurrent builds per tile via `OnceLock` so multi-threaded Rayon chunk
/// generation and Horizon LOD meshing never build the same cold tile twice.
pub struct TileCache {
    shards: [RwLock<FxHashMap<i64, TileSlot>>; TILE_CACHE_SHARDS],
}

impl TileCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(FxHashMap::default())),
        }
    }

    pub fn get_or_build<F>(&self, tile_x: i32, tile_z: i32, build: F) -> Arc<Tile>
    where
        F: FnOnce(i32, i32) -> Tile,
    {
        let key = pack_pos(tile_x, tile_z);
        let shard_idx = ((key as u64).wrapping_mul(0x517c_c1b7_2722_0a95) >> 58) as usize
            & (TILE_CACHE_SHARDS - 1);
        let shard = &self.shards[shard_idx];

        let slot = if let Ok(guard) = shard.read()
            && let Some(existing) = guard.get(&key)
        {
            Arc::clone(existing)
        } else if let Ok(mut guard) = shard.write() {
            if guard.len() >= MAX_TILES_PER_SHARD {
                guard.clear();
            }
            Arc::clone(
                guard
                    .entry(key)
                    .or_insert_with(|| Arc::new(OnceLock::new())),
            )
        } else {
            return Arc::new(build(tile_x, tile_z));
        };

        Arc::clone(slot.get_or_init(|| Arc::new(build(tile_x, tile_z))))
    }
}

impl Default for TileCache {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
#[must_use]
pub const fn block_to_tile(block_coord: i32) -> i32 {
    block_coord >> (TILE_FACTOR + 4)
}

#[inline]
#[must_use]
pub const fn tile_origin_block(tile_coord: i32) -> i32 {
    tile_coord << (TILE_FACTOR + 4)
}

/// Constructs a boxed `Tile` filled by `eval_cell(world_x, world_z, &mut cell)` and post-filtered.
pub fn build_tile<F>(tile_x: i32, tile_z: i32, filters: &WorldFilters, eval_cell: F) -> Tile
where
    F: Fn(f32, f32, &mut Cell),
{
    let origin_x = tile_origin_block(tile_x) - BORDER_BLOCKS as i32;
    let origin_z = tile_origin_block(tile_z) - BORDER_BLOCKS as i32;

    let mut cells_vec = vec![Cell::new(); TILE_ARRAY_SIZE];
    for dz in 0..TILE_TOTAL {
        let wz = (origin_z + dz as i32) as f32;
        let row = dz * TILE_TOTAL;
        for dx in 0..TILE_TOTAL {
            let wx = (origin_x + dx as i32) as f32;
            eval_cell(wx, wz, &mut cells_vec[row + dx]);
        }
    }

    let mut boxed = cells_vec.into_boxed_slice();
    filters.apply_all(tile_x, tile_z, &mut boxed);
    Tile {
        tile_x,
        tile_z,
        cells: boxed,
    }
}
