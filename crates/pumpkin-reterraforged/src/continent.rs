//! Exact `ReTerraForged` 0.0.36 `AdvancedContinentGenerator` (`MULTI_IMPROVED`),
//! `ContinentDistances` ray-marching, and concurrent `Rivermap` cache.

use std::sync::{Arc, OnceLock, RwLock};

use crate::cell::{Cell, ControlPoints, FxHashMap, Levels, Seed, pack_pos};
use crate::noise::{Domain, Noise, cell_2d, floor, lerp, map, noises, round, val_coord_2d};
use crate::preset::{ContinentSettings, RiverSettings};
use crate::rivermap::{Rivermap, SimpleRiverGenerator};

const RIVER_CACHE_SHARDS: usize = 32;
const CENTER_CORRECTION: f32 = 0.35;

type RiverSlot = Arc<OnceLock<Arc<Rivermap>>>;

/// Sharded single-flight `Rivermap` cache keyed by packed `(continent_x, continent_z)`.
struct RiverCache {
    shards: [RwLock<FxHashMap<i64, RiverSlot>>; RIVER_CACHE_SHARDS],
}

impl RiverCache {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(FxHashMap::default())),
        }
    }

    fn get_or_insert_with<F>(&self, id: i64, create: F) -> Arc<Rivermap>
    where
        F: FnOnce() -> Rivermap,
    {
        let shard_idx = ((id as u64).wrapping_mul(0x517c_c1b7_2722_0a95) >> 59) as usize
            & (RIVER_CACHE_SHARDS - 1);
        let shard = &self.shards[shard_idx];
        let slot = if let Ok(guard) = shard.read()
            && let Some(existing) = guard.get(&id)
        {
            Arc::clone(existing)
        } else if let Ok(mut guard) = shard.write() {
            Arc::clone(guard.entry(id).or_insert_with(|| Arc::new(OnceLock::new())))
        } else {
            return Arc::new(create());
        };
        Arc::clone(slot.get_or_init(|| Arc::new(create())))
    }
}

/// Exact port of `ReTerraForged` `AdvancedContinentGenerator`.
pub struct AdvancedContinent {
    seed: i32,
    skipping_seed: i32,
    variance_seed: i32,
    continent_scale: i32,
    frequency: f32,
    jitter: f32,
    has_skipping: bool,
    skip_threshold: f32,
    variance: f32,
    control_points: ControlPoints,
    warp: Domain,
    cliff_noise: Noise,
    bay_noise: Noise,
    river_gen: SimpleRiverGenerator,
    river_cache: RiverCache,
}

impl AdvancedContinent {
    #[must_use]
    pub fn new(
        seed: &mut Seed,
        settings: &ContinentSettings,
        control_points: ControlPoints,
        river_settings: &RiverSettings,
        levels: Levels,
    ) -> Self {
        let root_seed = seed.root();
        let grid_seed = seed.next();
        let skipping_seed = seed.next();
        let variance_seed = seed.next();
        let tectonic_scale = (settings.continent_scale * 4).max(1);
        let frequency = 1.0 / tectonic_scale as f32;

        let warp_scale = round(tectonic_scale as f32 * 0.225).max(1);
        let warp_strength = round(tectonic_scale as f32 * 0.33) as f32;
        let warp = Domain::domain_warp(
            noises::perlin2_full(
                seed.next(),
                warp_scale,
                settings.continent_noise_octaves,
                settings.continent_noise_lacunarity,
                settings.continent_noise_gain,
            ),
            noises::perlin2_full(
                seed.next(),
                warp_scale,
                settings.continent_noise_octaves,
                settings.continent_noise_lacunarity,
                settings.continent_noise_gain,
            ),
            noises::constant(warp_strength),
        );

        let cliff_base = noises::clamp_map01(
            noises::simplex2(seed.next(), (settings.continent_scale / 2).max(1), 2),
            0.1,
            0.25,
        );
        let cliff_noise =
            noises::frequency(cliff_base, tectonic_scale as f32, tectonic_scale as f32);

        let bay_base = noises::add_const(
            noises::mul_const(noises::simplex(seed.next(), 100, 1), 0.1),
            0.9,
        );
        let bay_noise = noises::frequency(bay_base, tectonic_scale as f32, tectonic_scale as f32);

        let river_gen = SimpleRiverGenerator::new(
            root_seed,
            settings.continent_scale,
            control_points,
            river_settings,
            levels,
        );

        Self {
            seed: grid_seed,
            skipping_seed,
            variance_seed,
            continent_scale: settings.continent_scale,
            frequency,
            jitter: settings.continent_jitter,
            has_skipping: settings.continent_skipping > 0.0,
            skip_threshold: settings.continent_skipping,
            variance: settings.continent_size_variance,
            control_points,
            warp,
            cliff_noise,
            bay_noise,
            river_gen,
            river_cache: RiverCache::new(),
        }
    }

    #[inline]
    #[must_use]
    pub const fn control_points(&self) -> ControlPoints {
        self.control_points
    }

    #[inline]
    fn coastal_shape(&self, fx: f32, fz: f32, mut dist: f32) -> f32 {
        if dist > self.control_points.shallow_ocean && dist < self.control_points.inland {
            let a = dist / self.control_points.inland;
            let cliff = self.cliff_noise.compute(fx, fz, 0);
            dist = lerp(dist * cliff, dist, a);
            if dist < self.control_points.shallow_ocean {
                dist = self.control_points.shallow_ocean * self.bay_noise.compute(fx, fz, 0);
            }
        }
        dist
    }

    /// Evaluates continent membership, edge distance, and corrected center for world `(x, z)`.
    pub fn apply(&self, cell: &mut Cell, x: f32, z: f32) {
        let (wx, wz) = self.warp.warp(x, z, 0);
        let fx = wx * self.frequency;
        let fz = wz * self.frequency;
        let xi = floor(fx);
        let zi = floor(fz);

        // 1. Nearest Voronoi site in 3x3 neighborhood
        let mut nearest = f32::MAX;
        let mut cell_x = xi;
        let mut cell_z = zi;
        let mut px0 = fx;
        let mut pz0 = fz;
        for cy in (zi - 1)..=(zi + 1) {
            for cx in (xi - 1)..=(xi + 1) {
                let v = cell_2d(self.seed, cx, cy);
                let px = cx as f32 + v.0 * self.jitter;
                let pz = cy as f32 + v.1 * self.jitter;
                let dx = fx - px;
                let dz = fz - pz;
                let d2 = dx * dx + dz * dz;
                if d2 < nearest {
                    nearest = d2;
                    px0 = px;
                    pz0 = pz;
                    cell_x = cx;
                    cell_z = cy;
                }
            }
        }

        // 2. Exact perpendicular-bisector distance^2 to nearest Voronoi boundary
        let mut nearest_edge_sq = f32::MAX;
        let mut sum_x = 0.0f32;
        let mut sum_z = 0.0f32;
        for cy2 in (cell_z - 1)..=(cell_z + 1) {
            for cx2 in (cell_x - 1)..=(cell_x + 1) {
                if cx2 != cell_x || cy2 != cell_z {
                    let v2 = cell_2d(self.seed, cx2, cy2);
                    let px2 = cx2 as f32 + v2.0 * self.jitter;
                    let pz2 = cy2 as f32 + v2.1 * self.jitter;
                    let mx = f32::midpoint(px0, px2);
                    let mz = f32::midpoint(pz0, pz2);
                    let dx = -(pz2 - pz0);
                    let dz = px2 - px0;
                    let denom = dx * dx + dz * dz;
                    let proj = if denom > 0.0 {
                        ((fx - mx) * dx + (fz - mz) * dz) / denom
                    } else {
                        0.0
                    };
                    let bx = mx + dx * proj;
                    let bz = mz + dz * proj;
                    let ex = fx - bx;
                    let ez = fz - bz;
                    let d2 = ex * ex + ez * ez;
                    sum_x += px2;
                    sum_z += pz2;
                    if d2 < nearest_edge_sq {
                        nearest_edge_sq = d2;
                    }
                }
            }
        }

        cell.continent_distance = nearest_edge_sq.sqrt();

        // 3. Continent skipping (origin cell (0, 0) is never skipped)
        let skip = self.has_skipping
            && !(cell_x == 0 && cell_z == 0)
            && (0.5 + val_coord_2d(self.skipping_seed, cell_x, cell_z) * 0.5) < self.skip_threshold;

        if !skip {
            cell.continent_id = 0.5 + val_coord_2d(self.seed, cell_x, cell_z) * 0.5;

            let mut dist = nearest_edge_sq;
            if self.variance > 0.0 && !(cell_x == 0 && cell_z == 0) {
                let size_val = 0.5 + val_coord_2d(self.variance_seed, cell_x, cell_z) * 0.5;
                let size_mod = map(size_val, 0.0, self.variance, self.variance);
                dist *= size_mod;
            }
            dist = dist.sqrt();
            dist = map(dist, 0.05, 0.25, 0.2);

            // Exact RTF double coastal shaping pass in the coastal band
            dist = self.coastal_shape(fx, fz, dist);
            if dist < self.control_points.inland && dist >= self.control_points.shallow_ocean {
                dist = self.coastal_shape(fx, fz, dist);
            }
            cell.continent_edge = dist;

            cell.continent_x =
                (lerp(px0, sum_x * 0.125, CENTER_CORRECTION) / self.frequency) as i32;
            cell.continent_z =
                (lerp(pz0, sum_z * 0.125, CENTER_CORRECTION) / self.frequency) as i32;
        }
    }

    /// Lightweight edge-value query used during river ray-marching and climate sampling.
    #[must_use]
    pub fn get_edge_value(&self, x: f32, z: f32) -> f32 {
        let mut cell = Cell::new();
        self.apply(&mut cell, x, z);
        cell.continent_edge
    }

    /// Returns the corrected nearest continent center `(cx, cz)` for world `(x, z)`.
    #[must_use]
    pub fn get_nearest_center(&self, x: f32, z: f32) -> (i32, i32) {
        let mut cell = Cell::new();
        self.apply(&mut cell, x, z);
        (cell.continent_x, cell.continent_z)
    }

    /// Ray-march + binary search distance from continent center `(cx, cz)` along `(dx, dz)`
    /// to the Voronoi continent cell boundary (`ContinentDistances.toEdge`).
    #[must_use]
    pub fn distance_to_edge(&self, cx: i32, cz: i32, dx: f32, dz: f32) -> f32 {
        let mut distance = (self.continent_scale * 4) as f32;
        for _ in 0..10 {
            let px = cx as f32 + dx * distance;
            let pz = cz as f32 + dz * distance;
            let (ncx, ncz) = self.get_nearest_center(px, pz);
            distance += distance;
            if ncx != cx || ncz != cz {
                let mut low = 0.0f32;
                let mut high = distance;
                for _ in 0..50 {
                    if high - low < 50.0 {
                        break;
                    }
                    let mid = f32::midpoint(low, high);
                    let (mcx, mcz) =
                        self.get_nearest_center(cx as f32 + dx * mid, cz as f32 + dz * mid);
                    if mcx == cx && mcz == cz {
                        low = mid;
                    } else {
                        high = mid;
                    }
                }
                return high;
            }
        }
        distance
    }

    /// Ray-march + binary search distance from continent center `(cx, cz)` along `(dx, dz)`
    /// until `continent_edge <= shallow_ocean` (`ContinentDistances.toOcean`).
    #[must_use]
    pub fn distance_to_ocean(&self, cx: i32, cz: i32, dx: f32, dz: f32) -> f32 {
        let mut high = self.distance_to_edge(cx, cz, dx, dz);
        let mut low = 0.0f32;
        for _ in 0..50 {
            if high - low < 10.0 {
                break;
            }
            let mid = f32::midpoint(low, high);
            let edge = self.get_edge_value(cx as f32 + dx * mid, cz as f32 + dz * mid);
            if edge > self.control_points.shallow_ocean {
                low = mid;
            } else {
                high = mid;
            }
        }
        high
    }

    /// Looks up or lazily generates the cached `Rivermap` for the continent containing `cell`.
    #[must_use]
    pub fn get_rivermap(&self, cx: i32, cz: i32) -> Arc<Rivermap> {
        let id = pack_pos(cx, cz);
        self.river_cache
            .get_or_insert_with(id, || self.river_gen.generate_rivers(self, cx, cz, id))
    }
}
