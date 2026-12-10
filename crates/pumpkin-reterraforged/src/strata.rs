//! Exact `ReTerraForged` 0.0.36 geological `StrataRule`, `ErodeFeature` cliff/scree/volcano
//! surface material resolution, snowline erosion, and fast 3D cave density.

use crate::cell::{BiomeType, Cell, JavaRandom, Levels, Seed, TerrainType};
use crate::noise::{Noise, clamp, floor, lerp, noises, round, single_perlin};
use crate::preset::SurfaceErosionSettings;

const STRATA_STACK_COUNT: usize = 100;
const HEIGHT_MODIFIER: f32 = 6.0 / 255.0;
const SLOPE_MODIFIER: f32 = 3.0 / 255.0;
const SEDIMENT_NOISE: f32 = 3.0 / 255.0;
const SCREE_VALUE: f32 = 0.55;

/// Geological rock strata types (game-independent enum mapped by `PunyPumpkin` & Horizon).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RockKind {
    Stone,
    Andesite,
    Diorite,
    Granite,
    Tuff,
    Calcite,
    Deepslate,
    Sandstone,
    RedSandstone,
    Terracotta,
    OrangeTerracotta,
    YellowTerracotta,
    BrownTerracotta,
    RedTerracotta,
    WhiteTerracotta,
    LightGrayTerracotta,
    Basalt,
    Blackstone,
    Magma,
    Gravel,
    Clay,
    Dirt,
    CoarseDirt,
}

/// Top-layer surface material decided by `ReTerraForged` climate + erosion + snow rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SurfaceKind {
    Grass,
    Podzol,
    Mycelium,
    Sand,
    RedSand,
    Gravel,
    Clay,
    CoarseDirt,
    SmoothSandstone,
    SmoothRedSandstone,
    SnowBlock,
    Rock(RockKind),
    VolcanoMagma,
    VolcanoBlackstone,
    BadlandsTerracotta,
}

#[derive(Clone, Debug)]
struct StrataLayer {
    rock: RockKind,
    depth_noise: Noise,
    seed: i32,
}

#[derive(Clone, Debug)]
struct StrataStack {
    layers: Vec<StrataLayer>,
}

const SOIL_ROCKS: [RockKind; 3] = [RockKind::Dirt, RockKind::CoarseDirt, RockKind::Gravel];
const SEDIMENT_ROCKS: [RockKind; 3] = [RockKind::Gravel, RockKind::Sandstone, RockKind::Clay];
const CLAY_ROCKS: [RockKind; 2] = [RockKind::Clay, RockKind::Terracotta];
const BEDROCK_ROCKS: [RockKind; 6] = [
    RockKind::Stone,
    RockKind::Andesite,
    RockKind::Diorite,
    RockKind::Granite,
    RockKind::Tuff,
    RockKind::Calcite,
];

const BADLANDS_BANDS: [RockKind; 16] = [
    RockKind::Terracotta,
    RockKind::OrangeTerracotta,
    RockKind::Terracotta,
    RockKind::YellowTerracotta,
    RockKind::Terracotta,
    RockKind::BrownTerracotta,
    RockKind::Terracotta,
    RockKind::WhiteTerracotta,
    RockKind::LightGrayTerracotta,
    RockKind::Terracotta,
    RockKind::RedTerracotta,
    RockKind::OrangeTerracotta,
    RockKind::Terracotta,
    RockKind::BrownTerracotta,
    RockKind::Terracotta,
    RockKind::OrangeTerracotta,
];

/// Exact port of `ReTerraForged` `StrataRule` + `ErodeFeature` + `DecorateSnowFeature`.
pub struct StrataEngine {
    selector: Noise,
    variance: Noise,
    rand_noise: Noise,
    stacks: Vec<StrataStack>,
    settings: SurfaceErosionSettings,
    levels: Levels,
    cave_seed_a: i32,
    cave_seed_b: i32,
    cave_seed_c: i32,
}

impl StrataEngine {
    #[must_use]
    pub fn new(world_seed: i64, settings: SurfaceErosionSettings, levels: Levels) -> Self {
        let mut s = Seed::new((world_seed as i32).wrapping_add(1_234_153));
        let strata_scale = settings.strata_region_size.max(64);

        let mut selector = noises::worley(s.next(), strata_scale);
        selector = noises::warp_perlin(
            selector,
            s.next(),
            (strata_scale / 4).max(1),
            2,
            strata_scale as f32 * 0.5,
        );
        selector = noises::warp_perlin(selector, s.next(), 15, 2, 30.0);

        let strata_depth = noises::perlin(s.next(), strata_scale, 3);
        let variance = noises::perlin(world_seed as i32, 100, 1);
        let rand_noise = noises::white((world_seed as i32).wrapping_add(99_371), 1);

        let mut rng = JavaRandom::new(world_seed.wrapping_add(1_234_153));
        let mut stacks = Vec::with_capacity(STRATA_STACK_COUNT);
        for _ in 0..STRATA_STACK_COUNT {
            let mut layers = Vec::with_capacity(24);
            add_group(
                &mut layers,
                &SOIL_ROCKS,
                0,
                1,
                0.10,
                0.25,
                &strata_depth,
                &mut rng,
            );
            add_group(
                &mut layers,
                &SEDIMENT_ROCKS,
                0,
                2,
                0.05,
                0.15,
                &strata_depth,
                &mut rng,
            );
            add_group(
                &mut layers,
                &CLAY_ROCKS,
                0,
                2,
                0.05,
                0.10,
                &strata_depth,
                &mut rng,
            );
            add_group(
                &mut layers,
                &BEDROCK_ROCKS,
                10,
                30,
                0.10,
                1.50,
                &strata_depth,
                &mut rng,
            );
            stacks.push(StrataStack { layers });
        }

        let cs = (world_seed as i32).wrapping_mul(0x27d4_eb2d);
        Self {
            selector,
            variance,
            rand_noise,
            stacks,
            settings,
            levels,
            cave_seed_a: cs ^ 0x1357_9bdf,
            cave_seed_b: cs ^ 0x2468_ace1,
            cave_seed_c: cs ^ 0x55aa_33cc,
        }
    }

    #[inline]
    fn sample_variance(&self, x: f32, z: f32, scale_i: i32, bias_i: i32) -> f32 {
        self.variance.compute(x, z, 0) * (scale_i as f32 / 255.0) + (bias_i as f32 / 255.0)
    }

    /// Evaluates geological strata rock at `(x, y, z)` (`StrataRule.tryApply`).
    #[must_use]
    pub fn rock_at(
        &self,
        x: i32,
        y: i32,
        z: i32,
        surface_y: i32,
        terrain: TerrainType,
    ) -> RockKind {
        if terrain == TerrainType::Badlands {
            let band_warp = (self.variance.compute(x as f32 * 0.5, z as f32 * 0.5, 0) * 6.0) as i32;
            let idx = ((y + band_warp).rem_euclid(BADLANDS_BANDS.len() as i32)) as usize;
            return BADLANDS_BANDS[idx];
        }
        if matches!(terrain, TerrainType::Volcano | TerrainType::VolcanoPipe) {
            return if y < 0 {
                RockKind::Deepslate
            } else {
                RockKind::Basalt
            };
        }
        if y < -4 {
            return RockKind::Deepslate;
        }
        if y < 4 {
            // Smooth deepslate transition band (-4..+4)
            let n = self.rand_noise.compute(x as f32, z as f32, y);
            if (y + 4) as f32 / 8.0 < n {
                return RockKind::Deepslate;
            }
        }

        let fx = x as f32;
        let fz = z as f32;
        let stack_idx = ((self.selector.compute(fx, fz, 0) * self.stacks.len() as f32) as usize)
            .min(self.stacks.len() - 1);
        let stack = &self.stacks[stack_idx];
        if stack.layers.is_empty() {
            return RockKind::Stone;
        }

        let mut depths = [0.0f32; 40];
        let count = stack.layers.len().min(40);
        let mut sum = 0.0f32;
        for (i, layer) in stack.layers.iter().take(count).enumerate() {
            let d = layer.depth_noise.compute(fx, fz, layer.seed).max(0.001);
            depths[i] = d;
            sum += d;
        }
        let span = surface_y.max(1) as f32;
        let inv_sum = span / sum.max(1e-4);
        let mut cursor = surface_y;
        for i in 0..count {
            cursor -= round(depths[i] * inv_sum);
            if y > cursor {
                return stack.layers[i].rock;
            }
        }
        stack.layers[count - 1].rock
    }

    /// Evaluates `ReTerraForged` `ErodeFeature` + `DecorateSnowFeature` surface material & snow state.
    #[expect(clippy::too_many_lines)]
    #[must_use]
    pub fn resolve_surface(
        &self,
        cell: &Cell,
        x: i32,
        z: i32,
        surface_y: i32,
    ) -> (SurfaceKind, bool, u8) {
        let fx = x as f32;
        let fz = z as f32;
        let sea = self.levels.water_level;

        // Underwater ocean/river/lake beds
        if surface_y < sea - 1 {
            let bed = if cell.terrain.is_deep_ocean() {
                SurfaceKind::Gravel
            } else if cell.terrain.is_river() || cell.terrain.is_lake() {
                let n = self.variance.compute(fx * 2.0, fz * 2.0, 0);
                if n > 0.65 {
                    SurfaceKind::Clay
                } else if n > 0.35 {
                    SurfaceKind::Sand
                } else {
                    SurfaceKind::Gravel
                }
            } else {
                SurfaceKind::Sand
            };
            return (bed, false, 0);
        }

        // Volcano caldera pipe
        if cell.terrain == TerrainType::VolcanoPipe {
            let surf = if x
                .wrapping_mul(31)
                .wrapping_add(z.wrapping_mul(17))
                .trailing_zeros()
                >= 2
            {
                SurfaceKind::VolcanoMagma
            } else {
                SurfaceKind::VolcanoBlackstone
            };
            return (surf, false, 0);
        }

        // Badlands keep banded terracotta
        if cell.terrain == TerrainType::Badlands {
            return (SurfaceKind::BadlandsTerracotta, false, 0);
        }

        // Beaches and stony shores
        if cell.terrain == TerrainType::Beach && surface_y <= sea + 5 {
            if cell.erosion <= -0.85 {
                let rock = self.rock_at(x, surface_y, z, surface_y, cell.terrain);
                return (SurfaceKind::Rock(rock), false, 0);
            }
            return (SurfaceKind::Sand, false, 0);
        }

        // Base biome top
        let base_top = match cell.biome_type {
            BiomeType::Desert => SurfaceKind::Sand,
            BiomeType::Taiga => {
                if self.variance.compute(fx * 1.5, fz * 1.5, 0) > 0.62 {
                    SurfaceKind::Podzol
                } else {
                    SurfaceKind::Grass
                }
            }
            BiomeType::Tundra | BiomeType::Alpine => SurfaceKind::SnowBlock,
            _ => SurfaceKind::Grass,
        };

        // ReTerraForged ErodeFeature cliff / scree / soil stripping
        let r0 = self.rand_noise.compute(fx, fz, 0);
        let r1 = self.rand_noise.compute(fx, fz, 1);
        let r2 = self.rand_noise.compute(fx, fz, 2);
        let height = cell.height + r0 * HEIGHT_MODIFIER;
        let steepness = cell.gradient + r1 * SLOPE_MODIFIER;

        let mut top = base_top;
        let mut rock_exposed = false;
        if !cell.terrain.is_river() && !cell.terrain.is_wetland() {
            if steepness > self.settings.rock_steepness
                || height
                    > self.sample_variance(
                        fx,
                        fz,
                        self.settings.rock_variance,
                        self.settings.rock_min,
                    )
            {
                let rock = self.rock_at(x, surface_y, z, surface_y, cell.terrain);
                top = SurfaceKind::Rock(rock);
                rock_exposed = true;
            } else if steepness > self.settings.dirt_steepness
                && height
                    > self.sample_variance(
                        fx,
                        fz,
                        self.settings.dirt_variance,
                        self.settings.dirt_min,
                    )
            {
                top = match base_top {
                    SurfaceKind::Sand => SurfaceKind::SmoothSandstone,
                    SurfaceKind::RedSand => SurfaceKind::SmoothRedSandstone,
                    _ => SurfaceKind::CoarseDirt,
                };
            }

            if !rock_exposed && steepness >= self.settings.scree_steepness {
                let scree = cell.sediment * 16.0 + r2 * SEDIMENT_NOISE;
                if scree > SCREE_VALUE {
                    top = SurfaceKind::Gravel;
                }
            }
        }

        // Snowline & ReTerraForged DecorateSnowFeature (strips snow off steep cliffs!)
        let mut has_snow = false;
        let mut snow_layers = 0u8;
        let cold_biome = matches!(
            cell.biome_type,
            BiomeType::Tundra | BiomeType::Alpine | BiomeType::ColdSteppe
        ) || cell.temperature < 0.22;

        let above_snowline = if self.settings.snow_line >= 0 {
            let wide = (self.variance.compute(fx, fz, 0) - 0.5) * 2.0;
            let local = (self.rand_noise.compute(fx, fz, 6) - 0.5) * 2.0;
            let temp_shift = (cell.temperature - 0.5) * 70.0;
            let line = self.settings.snow_line as f32
                + temp_shift
                + self.settings.snow_variation as f32 * (0.8 * wide + 0.2 * local);
            surface_y as f32 >= line
        } else {
            false
        };

        if surface_y >= sea && (cold_biome || above_snowline) {
            let var = -self.sample_variance(fx, fz, 16, 0);
            let h_n = self.rand_noise.compute(fx, fz, 4) * HEIGHT_MODIFIER;
            let s_n = self.rand_noise.compute(fx, fz, 5) * SLOPE_MODIFIER;
            let v_mod = if cell.terrain == TerrainType::Volcano {
                0.15
            } else {
                0.0
            };
            let sh = cell.height + var + h_n + v_mod;
            let ss = cell.gradient + var + s_n + v_mod;
            let eroded_off = ss > self.settings.rock_steepness
                || (ss > 0.45 && sh > 95.0 / 255.0)
                || (ss > self.settings.dirt_steepness
                    && sh
                        > self.sample_variance(
                            fx,
                            fz,
                            self.settings.dirt_variance,
                            self.settings.dirt_min,
                        ));

            if !eroded_off {
                has_snow = true;
                let frac = (cell.height * self.levels.world_height as f32).fract();
                let lvl = round(frac * 8.0).clamp(1, 8) as u8;
                if lvl >= 8 || above_snowline {
                    top = SurfaceKind::SnowBlock;
                    snow_layers = 0;
                } else {
                    snow_layers = lvl;
                }
            }
        }

        (top, has_snow, snow_layers)
    }

    /// Fast, dry, interconnected 3D spaghetti + cavern cave density (`< 0.0` means air).
    /// Respects ocean/river floors (leaves solid floor under water so caves never flood).
    #[must_use]
    pub fn cave_density(&self, x: i32, y: i32, z: i32, surface_y: i32) -> f32 {
        // Keep bedrock floor and thin crust beneath oceans/rivers sealed
        if y <= -58 || y >= surface_y - 4 {
            return 1.0;
        }
        if surface_y <= self.levels.water_level + 2 && y >= surface_y - 10 {
            return 1.0;
        }

        let fx = x as f32;
        let fy = y as f32;
        let fz = z as f32;

        // Spaghetti tunnels: intersection of two 3D-sliced Perlin fields near zero
        let y_slice_a = floor(fy * 0.022);
        let yf_a = fy * 0.022 - y_slice_a as f32;
        let a0 = single_perlin(
            fx * 0.016,
            fz * 0.016,
            self.cave_seed_a.wrapping_add(y_slice_a.wrapping_mul(131)),
            crate::noise::Interpolation::Curve3,
        );
        let a1 = single_perlin(
            fx * 0.016,
            fz * 0.016,
            self.cave_seed_a
                .wrapping_add((y_slice_a + 1).wrapping_mul(131)),
            crate::noise::Interpolation::Curve3,
        );
        let na = lerp(a0, a1, yf_a);

        let y_slice_b = floor(fy * 0.022 + 17.3);
        let yf_b = fy * 0.022 + 17.3 - y_slice_b as f32;
        let b0 = single_perlin(
            fx * 0.016 + 31.7,
            fz * 0.016 - 19.3,
            self.cave_seed_b.wrapping_add(y_slice_b.wrapping_mul(131)),
            crate::noise::Interpolation::Curve3,
        );
        let b1 = single_perlin(
            fx * 0.016 + 31.7,
            fz * 0.016 - 19.3,
            self.cave_seed_b
                .wrapping_add((y_slice_b + 1).wrapping_mul(131)),
            crate::noise::Interpolation::Curve3,
        );
        let nb = lerp(b0, b1, yf_b);

        let spaghetti = na * na + nb * nb;
        if spaghetti < 0.014 {
            return -1.0;
        }

        // Deep cheese caverns below Y=40
        if y < 40 {
            let y_slice_c = floor(fy * 0.014);
            let yf_c = fy * 0.014 - y_slice_c as f32;
            let c0 = single_perlin(
                fx * 0.009,
                fz * 0.009,
                self.cave_seed_c.wrapping_add(y_slice_c.wrapping_mul(257)),
                crate::noise::Interpolation::Curve3,
            );
            let c1 = single_perlin(
                fx * 0.009,
                fz * 0.009,
                self.cave_seed_c
                    .wrapping_add((y_slice_c + 1).wrapping_mul(257)),
                crate::noise::Interpolation::Curve3,
            );
            let depth_fade = clamp((40.0 - fy) / 36.0, 0.0, 1.0);
            if lerp(c0, c1, yf_c) > 0.56 - 0.14 * depth_fade {
                return -1.0;
            }
        }

        1.0
    }
}

#[allow(clippy::too_many_arguments)]
fn add_group(
    out: &mut Vec<StrataLayer>,
    palette: &[RockKind],
    min_layers: i32,
    max_layers: i32,
    min_depth: f32,
    max_depth: f32,
    strata_depth: &Noise,
    rng: &mut JavaRandom,
) {
    let count = min_layers + round(rng.next_float() * (max_layers - min_layers) as f32);
    let group_seed = rng.next_int();
    let mut last_idx: Option<usize> = None;
    for _ in 0..count {
        let mut chosen = None;
        for _ in 0..3 {
            let idx = rng.next_int_bound(palette.len() as i32) as usize;
            if Some(idx) != last_idx {
                chosen = Some(idx);
                break;
            }
        }
        if let Some(idx) = chosen {
            last_idx = Some(idx);
            let depth = lerp(min_depth, max_depth, rng.next_float());
            let depth_noise = noises::shift_seed(
                noises::mul_const(strata_depth.clone(), depth),
                rng.next_int(),
            );
            out.push(StrataLayer {
                rock: palette[idx],
                depth_noise,
                seed: group_seed,
            });
        }
    }
}
