//! Exact `ReTerraForged` 0.0.36 climate engine (`ClimateModule.java`, `Climate.java`,
//! `BiomeType.java` with pixel-exact 256x256 `biomes.png` Whittaker lookup).

use std::cell::RefCell;
use std::sync::OnceLock;

use crate::cell::{BiomeType, Cell, ControlPoints, Levels, Seed, TerrainType};
use crate::continent::AdvancedContinent;
use crate::noise::{
    DistanceFunction, EdgeFunction, Noise, cell_2d, clamp, floor, map, noises, round, val_coord_2d,
};
use crate::preset::ClimateSettings;
use crate::tables::BIOMES_RLE;

const BIOME_BY_ID: [BiomeType; 11] = [
    BiomeType::TropicalRainforest,
    BiomeType::Savanna,
    BiomeType::Desert,
    BiomeType::TemperateRainforest,
    BiomeType::TemperateForest,
    BiomeType::Grassland,
    BiomeType::ColdSteppe,
    BiomeType::Steppe,
    BiomeType::Taiga,
    BiomeType::Tundra,
    BiomeType::Alpine,
];

const BIOME_CELL_CACHE_LEN: usize = 512;
const BIOME_CELL_CACHE_MASK: usize = BIOME_CELL_CACHE_LEN - 1;

#[derive(Clone, Copy)]
struct CachedBiomeCell {
    engine_ptr: usize,
    win_x: i32,
    win_z: i32,
    region_id: f32,
    moisture: f32,
    temperature: f32,
    macro_id: f32,
}

impl Default for CachedBiomeCell {
    fn default() -> Self {
        Self {
            engine_ptr: 0,
            win_x: i32::MIN,
            win_z: i32::MIN,
            region_id: 0.0,
            moisture: 0.5,
            temperature: 0.5,
            macro_id: 0.0,
        }
    }
}

thread_local! {
    static BIOME_CELL_CACHE: RefCell<Vec<CachedBiomeCell>> =
        RefCell::new(vec![CachedBiomeCell::default(); BIOME_CELL_CACHE_LEN]);
}

fn whittaker_table() -> &'static [BiomeType] {
    static TABLE: OnceLock<Box<[BiomeType]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut out = vec![BiomeType::TemperateForest; 65536];
        let mut cursor = 0usize;
        for &(id, run_len) in &BIOMES_RLE {
            let biome = BIOME_BY_ID[(id as usize).min(BIOME_BY_ID.len() - 1)];
            let end = (cursor + run_len as usize).min(65536);
            out[cursor..end].fill(biome);
            cursor = end;
        }
        out.into_boxed_slice()
    })
}

/// Exact `ReTerraForged` Whittaker biome classification (`BiomeType.get(temp, moisture)`).
#[inline]
#[must_use]
pub fn classify_whittaker(temperature: f32, moisture: f32) -> BiomeType {
    let x = (round(255.0 * clamp(temperature, 0.0, 1.0)) as usize).min(255);
    let max_y = x + (255 - x) / 2;
    let y = (round(max_y as f32 * clamp(moisture, 0.0, 1.0)) as usize).min(x);
    whittaker_table()[y * 256 + x]
}

/// Exact port of `ReTerraForged` `ClimateModule` + `Climate`.
pub struct ClimateEngine {
    cell_seed: i32,
    biome_freq: f32,
    warp_strength: f32,
    warp_x: Noise,
    warp_z: Noise,
    moisture: Noise,
    temperature: Noise,
    macro_biome: Noise,
    edge_strength: f32,
    edge_offset_x: Noise,
    edge_offset_z: Noise,
    control_points: ControlPoints,
    levels: Levels,
}

impl ClimateEngine {
    #[must_use]
    pub fn new(
        seed: &mut Seed,
        settings: &ClimateSettings,
        control_points: ControlPoints,
        levels: Levels,
    ) -> Self {
        let biome_size = settings.biome_size.max(16);
        let biome_freq = 1.0 / biome_size as f32;
        let moist_scale = round(settings.moisture.scale as f32 * 2.5).max(1);
        let temp_scale = settings.temperature.scale.max(1);

        let cell_seed = seed.next();
        let warp_x = noises::add_const(
            noises::simplex(seed.next(), settings.biome_warp_scale, 2),
            -0.5,
        );
        let warp_z = noises::add_const(
            noises::simplex(seed.next(), settings.biome_warp_scale, 2),
            -0.5,
        );

        let mut ms = seed.offset(settings.moisture.seed_offset);
        let mut m = noises::simplex(ms.next(), moist_scale, 1);
        m = noises::clamp_map01(m, 0.125, 0.875);
        m = noises::frequency(m, 0.5, 1.0);
        m = noises::legacy_moisture(m, settings.moisture.falloff);
        m = settings.moisture.apply(m);
        m = noises::warp_perlin(
            m,
            ms.next(),
            (moist_scale / 2).max(1),
            1,
            moist_scale as f32 * 0.25,
        );
        m = noises::warp_perlin(
            m,
            ms.next(),
            (moist_scale / 6).max(1),
            2,
            moist_scale as f32 / 12.0,
        );

        let mut ts = seed.offset(settings.temperature.seed_offset);
        let mut t =
            noises::legacy_temperature(1.0 / temp_scale as f32, settings.temperature.falloff);
        t = settings.temperature.apply(t);
        t = noises::warp_perlin(t, ts.next(), temp_scale * 4, 2, (temp_scale * 4) as f32);
        t = noises::warp_perlin(t, ts.next(), temp_scale, 1, temp_scale as f32);

        let macro_biome = noises::worley(seed.next(), settings.macro_noise_size.max(1));

        let edge_base = noises::add_const(
            noises::simplex_full(
                0,
                settings.edge_scale.max(1),
                settings.edge_octaves.max(1),
                settings.edge_lacunarity,
                settings.edge_gain,
                79.869_484,
            ),
            -0.5,
        );
        let edge_offset_x = noises::shift_seed(edge_base.clone(), seed.next());
        let edge_offset_z = noises::shift_seed(edge_base, seed.next());

        Self {
            cell_seed,
            biome_freq,
            warp_strength: settings.biome_warp_strength as f32,
            warp_x,
            warp_z,
            moisture: m,
            temperature: t,
            macro_biome,
            edge_strength: settings.edge_strength as f32,
            edge_offset_x,
            edge_offset_z,
            control_points,
            levels,
        }
    }

    #[inline]
    fn modify_temp(&self, h: f32, temp: f32) -> f32 {
        if h > 0.75 {
            (temp - 0.05).max(0.0)
        } else if h > 0.45 {
            (temp - ((h - 0.45) / 0.3) * 0.05).max(0.0)
        } else {
            let clamped = h.max(self.levels.ground);
            let denom = (0.45 - self.levels.ground).max(1e-4);
            let delta = 1.0 - (clamped - self.levels.ground) / denom;
            (temp + delta * 0.05).min(1.0)
        }
    }

    fn lookup_biome_cell(
        &self,
        continent: &AdvancedContinent,
        win_x: i32,
        win_z: i32,
        center_x: f32,
        center_z: f32,
    ) -> (f32, f32, f32, f32) {
        let engine_ptr = std::ptr::from_ref(self) as usize;
        let slot = (engine_ptr
            ^ (win_x as u32 as usize).wrapping_mul(1619)
            ^ (win_z as u32 as usize).wrapping_mul(31337))
            & BIOME_CELL_CACHE_MASK;

        BIOME_CELL_CACHE.with(|cache| {
            let mut table = cache.borrow_mut();
            let entry = &mut table[slot];
            if entry.engine_ptr == engine_ptr && entry.win_x == win_x && entry.win_z == win_z {
                return (
                    entry.region_id,
                    entry.moisture,
                    entry.temperature,
                    entry.macro_id,
                );
            }

            let region_id = map(val_coord_2d(self.cell_seed, win_x, win_z), -1.0, 1.0, 2.0);
            let mut region_moisture = self.moisture.compute(center_x, center_z, 0);
            let region_temp = self.temperature.compute(center_x, center_z, 0);
            let macro_id = self.macro_biome.compute(center_x, center_z, 0);

            let center_edge = continent.get_edge_value(
                floor(center_x / self.biome_freq) as f32,
                floor(center_z / self.biome_freq) as f32,
            );
            region_moisture = clamp(region_moisture * (1.75 - center_edge), 0.0, 1.0);

            *entry = CachedBiomeCell {
                engine_ptr,
                win_x,
                win_z,
                region_id,
                moisture: region_moisture,
                temperature: region_temp,
                macro_id,
            };
            (region_id, region_moisture, region_temp, macro_id)
        })
    }

    fn apply_module(
        &self,
        continent: &AdvancedContinent,
        cell: &mut Cell,
        x: f32,
        z: f32,
        mask: bool,
    ) {
        let wx = (x + self.warp_x.compute(x, z, 0) * self.warp_strength) * self.biome_freq;
        let wz = (z + self.warp_z.compute(x, z, 0) * self.warp_strength) * self.biome_freq;
        let xi = floor(wx);
        let zi = floor(wz);

        let mut d1 = f32::MAX;
        let mut d2 = f32::MAX;
        let mut win_x = xi;
        let mut win_z = zi;
        let mut center_x = wx;
        let mut center_z = wz;

        for dz in -1..=1 {
            let cz = zi + dz;
            for dx in -1..=1 {
                let cx = xi + dx;
                let v = cell_2d(self.cell_seed, cx, cz);
                let px = cx as f32 + v.0;
                let pz = cz as f32 + v.1;
                let d = DistanceFunction::Euclidean.apply(px - wx, pz - wz);
                if d < d1 {
                    d2 = d1;
                    d1 = d;
                    win_x = cx;
                    win_z = cz;
                    center_x = px;
                    center_z = pz;
                } else if d < d2 {
                    d2 = d;
                }
            }
        }

        let (region_id, region_moisture, region_temp, macro_id) =
            self.lookup_biome_cell(continent, win_x, win_z, center_x, center_z);

        cell.biome_region_id = region_id;
        cell.macro_biome_id = macro_id;

        if mask {
            let edge_raw =
                EdgeFunction::Distance2Div.map_value(EdgeFunction::Distance2Div.apply(d1, d2));
            cell.biome_region_edge = 1.0 - edge_raw;

            if !cell.terrain.is_submerged()
                && !cell.terrain.is_mountain()
                && !cell.terrain.is_wetland()
                && cell.continent_edge <= self.control_points.coast_marker()
            {
                cell.terrain = TerrainType::Coast;
            }
        }

        cell.biome_type = classify_whittaker(region_temp, region_moisture);
        cell.temperature = self.modify_temp(cell.height, region_temp);
        cell.moisture = region_moisture;
    }

    /// Full `ReTerraForged` `Climate.apply` including organic biome-border domain warping.
    pub fn apply(&self, continent: &AdvancedContinent, cell: &mut Cell, x: f32, z: f32) {
        const EDGE_BLEND: f32 = 0.4;

        self.apply_module(continent, cell, x, z, true);

        if cell.height <= self.levels.water {
            if cell.terrain == TerrainType::Coast {
                cell.terrain = TerrainType::ShallowOcean;
            }
        } else if cell.biome_region_edge < EDGE_BLEND || cell.terrain == TerrainType::MountainChain
        {
            let modifier = 1.0 - map(cell.biome_region_edge, 0.0, EDGE_BLEND, EDGE_BLEND);
            let dist = self.edge_strength * modifier;
            let dx = self.edge_offset_x.compute(x, z, 0) * dist;
            let dz = self.edge_offset_z.compute(x, z, 0) * dist;
            self.apply_module(continent, cell, x + dx, z + dz, false);
        }
    }
}
