//! Exact `ReTerraForged` 0.0.36 terrain regions, landform populators (`Populators.java`),
//! tectonic mountain chain blender, volcano caldera generator, and continent lerpers.

use crate::cell::{Cell, ControlPoints, JavaRandom, Levels, Seed, TerrainType};
use crate::noise::{
    DistanceFunction, Domain, EdgeFunction, ErosionBlendMode, Interpolation, Noise, alpha, cell_2d,
    floor, lerp, map, noises, round, val_coord_2d,
};
use crate::preset::{TerrainSettings, TerrainTypeConfig, WorldProperties};

// Vanilla climate/erosion/weirdness slice midpoints used by ReTerraForged
const EROSION_LEVEL_0_MID: f32 = -0.89;
const EROSION_LEVEL_1_MID: f32 = -0.5775;
const EROSION_LEVEL_2_MID: f32 = -0.2225;
const EROSION_LEVEL_3_MID: f32 = 0.05;
const EROSION_LEVEL_4_MID: f32 = 0.25;
const EROSION_LEVEL_5_MID: f32 = 0.50;
const EROSION_LEVEL_6_MID: f32 = 0.775;
const WEIRDNESS_LOW_SLICE_DESC_MID: f32 = -0.158_333_34;
const WEIRDNESS_MID_SLICE_DESC_MID: f32 = -0.333_333_34;
const WEIRDNESS_HIGH_SLICE_DESC_MID: f32 = -0.483_333_32;
const WEIRDNESS_PEAK_MID: f32 = 0.0;

/// Voronoi region selector configuration (`RegionConfig.java`).
#[derive(Clone, Debug)]
pub struct RegionConfig {
    pub seed: i32,
    pub scale: i32,
    pub warp_x: Noise,
    pub warp_z: Noise,
    pub warp_strength: f32,
}

/// Warped `NATURAL`-distance Voronoi region partitioning (`RegionModule.java`).
pub struct RegionModule {
    seed: i32,
    frequency: f32,
    warp: Domain,
}

impl RegionModule {
    #[must_use]
    pub fn new(config: &RegionConfig) -> Self {
        Self {
            seed: config.seed.wrapping_add(7),
            frequency: 1.0 / config.scale.max(1) as f32,
            warp: Domain::domain_warp(
                config.warp_x.clone(),
                config.warp_z.clone(),
                noises::constant(config.warp_strength),
            ),
        }
    }

    pub fn apply(&self, cell: &mut Cell, x: f32, z: f32) {
        let (wx, wz) = self.warp.warp(x, z, 0);
        let px = wx * self.frequency;
        let py = wz * self.frequency;
        let xi = floor(px);
        let yi = floor(py);

        let mut d1 = f32::MAX;
        let mut d2 = f32::MAX;
        let mut win_x = xi;
        let mut win_y = yi;
        let mut win_vec = (0.0f32, 0.0f32);

        for dy in -1..=1 {
            let cy = yi + dy;
            for dx in -1..=1 {
                let cx = xi + dx;
                let vec = cell_2d(self.seed, cx, cy);
                let vx = cx as f32 + vec.0 * 0.7;
                let vy = cy as f32 + vec.1 * 0.7;
                let dist = DistanceFunction::Natural.apply(vx - px, vy - py);
                if dist < d1 {
                    d2 = d1;
                    d1 = dist;
                    win_x = cx;
                    win_y = cy;
                    win_vec = vec;
                } else if dist < d2 {
                    d2 = dist;
                }
            }
        }

        cell.terrain_region_id = map(val_coord_2d(self.seed, win_x, win_y), -1.0, 1.0, 2.0);
        let edge_raw =
            EdgeFunction::Distance2Div.map_value(EdgeFunction::Distance2Div.apply(d1, d2));
        let e = (1.0 - edge_raw).powf(1.5);
        cell.terrain_region_edge = if e <= 0.0 {
            0.0
        } else if e >= 0.5 {
            1.0
        } else {
            e * 2.0
        };
        cell.terrain_region_center_x = (win_x as f32 + win_vec.0 * 0.7) / self.frequency;
        cell.terrain_region_center_z = (win_y as f32 + win_vec.1 * 0.7) / self.frequency;
    }
}

/// Concrete terrain populator node (zero virtual dispatch).
#[derive(Clone, Debug)]
pub enum Populator {
    Terrain {
        terrain_type: TerrainType,
        base: Noise,
        height: Noise,
        erosion: Noise,
        weirdness: Noise,
        base_scale: f32,
        height_scale: f32,
        weight: f32,
    },
    Ocean {
        terrain_type: TerrainType,
        height: Noise,
        min_height: f32,
    },
    Volcano {
        cone: Noise,
        height_noise: Noise,
        lowlands: Noise,
        bias: f32,
        base_scale: f32,
        vertical_scale: f32,
        weight: f32,
    },
}

impl Populator {
    #[must_use]
    pub const fn weight(&self) -> f32 {
        match self {
            Self::Terrain { weight, .. } | Self::Volcano { weight, .. } => *weight,
            Self::Ocean { .. } => 1.0,
        }
    }

    pub fn apply(&self, cell: &mut Cell, x: f32, z: f32) {
        match self {
            Self::Terrain {
                terrain_type,
                base,
                height,
                erosion,
                weirdness,
                base_scale,
                height_scale,
                ..
            } => {
                let b = base.compute(x, z, 0) * *base_scale;
                let h = height.compute(x, z, 0) * *height_scale;
                cell.terrain = *terrain_type;
                cell.height = (b + h).max(0.0);
                cell.erosion = erosion.compute(x, z, 0);
                cell.weirdness = weirdness.compute(x, z, 0);
            }
            Self::Ocean {
                terrain_type,
                height,
                min_height,
            } => {
                cell.terrain = *terrain_type;
                cell.height = height.compute(x, z, 0).max(*min_height);
                cell.erosion = -1.1;
                cell.weirdness = -1.1;
            }
            Self::Volcano {
                cone,
                height_noise,
                lowlands,
                bias,
                base_scale,
                vertical_scale,
                ..
            } => {
                const INVERSION_POINT: f32 = 0.94;
                const BLEND_LOWER: f32 = 0.15;
                const BLEND_UPPER: f32 = 0.45;
                const BLEND_RANGE: f32 = 0.30;

                let mut value = cone.compute(x, z, 0);
                let limit = height_noise.compute(x, z, 0);
                let max_height = limit * INVERSION_POINT;
                cell.weirdness = WEIRDNESS_LOW_SLICE_DESC_MID;
                cell.erosion = EROSION_LEVEL_4_MID;
                cell.terrain = TerrainType::Volcano;

                if value > max_height {
                    let denom = (limit - max_height).max(1e-6);
                    let a = (value - max_height) / denom;
                    if a > 0.925 {
                        cell.terrain = TerrainType::VolcanoPipe;
                    }
                    value = max_height - (max_height * 0.2) * a;
                } else if value < BLEND_LOWER {
                    value += lowlands.compute(x, z, 0);
                } else if value < BLEND_UPPER {
                    let a2 = 1.0 - (value - BLEND_LOWER) / BLEND_RANGE;
                    value += lowlands.compute(x, z, 0) * a2;
                }

                cell.height = (*bias * *base_scale + value * *vertical_scale).max(0.0);
            }
        }
    }
}

pub fn modify_volcano_type(cell: &mut Cell, levels: Levels) {
    if cell.terrain == TerrainType::VolcanoPipe
        && (cell.height < levels.water || cell.river_mask < 0.85)
    {
        cell.terrain = TerrainType::Volcano;
    }
}

fn make_fancy(seed: &mut Seed, input: Noise) -> Noise {
    let erosion = noises::erosion_noise(
        input,
        seed.next(),
        2,
        0.65,
        128.0,
        0.15,
        3.1,
        0.8,
        ErosionBlendMode::Constant,
    );
    let dir = Domain::direction_warp(noises::perlin(seed.next(), 10, 1), noises::constant(2.0));
    noises::warp(erosion, dir)
}

#[allow(clippy::too_many_arguments)]
fn make_scaled(
    terrain_type: TerrainType,
    base: Noise,
    height: Noise,
    erosion: Noise,
    weirdness: Noise,
    cfg: &TerrainTypeConfig,
) -> Populator {
    Populator::Terrain {
        terrain_type,
        base,
        height: noises::horizontal(height, cfg.horizontal_scale),
        erosion: noises::horizontal(erosion, cfg.horizontal_scale),
        weirdness: noises::horizontal(weirdness, cfg.horizontal_scale),
        base_scale: cfg.base_scale,
        height_scale: cfg.vertical_scale,
        weight: cfg.weight,
    }
}

fn make_steppe(seed: &mut Seed, ground: &Noise, cfg: &TerrainTypeConfig) -> Populator {
    let scale_h = round(250.0 * cfg.horizontal_scale).max(4);
    let h = noises::mul(
        noises::perlin(seed.next(), scale_h, 1),
        noises::alpha(noises::perlin_lac(seed.next(), scale_h * 2, 3, 3.75), 0.45),
    );
    let warp_scale = (scale_h / 4).max(1);
    let d1 = Domain::domain_warp(
        noises::perlin_lac(seed.next(), warp_scale, 3, 3.0),
        noises::perlin_lac(seed.next(), warp_scale, 3, 3.0),
        noises::constant(warp_scale as f32),
    );
    let h = noises::warp(h, d1);
    let h = noises::warp_perlin(h, seed.next(), 256, 1, 200.0);
    let h = noises::add_const(noises::mul_const(h, 0.08), -0.02);
    Populator::Terrain {
        terrain_type: TerrainType::Steppe,
        base: ground.clone(),
        height: h,
        erosion: noises::constant(EROSION_LEVEL_4_MID),
        weirdness: noises::constant(WEIRDNESS_LOW_SLICE_DESC_MID),
        base_scale: cfg.base_scale,
        height_scale: cfg.vertical_scale,
        weight: cfg.weight,
    }
}

fn make_plains_impl(
    seed: &mut Seed,
    ground: &Noise,
    h_scale: f32,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
    terrain_type: TerrainType,
) -> Populator {
    let scale_h = round(250.0 * h_scale).max(4);
    let h = noises::mul(
        noises::perlin(seed.next(), scale_h, 1),
        noises::alpha(noises::perlin_lac(seed.next(), scale_h * 2, 3, 3.75), 0.45),
    );
    let warp_scale = (scale_h / 4).max(1);
    let d1 = Domain::domain_warp(
        noises::perlin_lac(seed.next(), warp_scale, 3, 3.5),
        noises::perlin_lac(seed.next(), warp_scale, 3, 3.5),
        noises::constant(warp_scale as f32),
    );
    let h = noises::warp(h, d1);
    let h = noises::warp_perlin(h, seed.next(), 256, 1, 256.0);
    let h = noises::add_const(noises::mul_const(h, 0.15 * vertical_scale), -0.02);
    Populator::Terrain {
        terrain_type,
        base: ground.clone(),
        height: h,
        erosion: noises::constant(EROSION_LEVEL_5_MID),
        weirdness: noises::constant(WEIRDNESS_LOW_SLICE_DESC_MID),
        base_scale: cfg.base_scale,
        height_scale: cfg.vertical_scale,
        weight: cfg.weight,
    }
}

fn make_plateau(
    seed: &mut Seed,
    ground: &Noise,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
) -> Populator {
    let valley = noises::invert(noises::perlin_ridge(seed.next(), 500, 1));
    let valley = noises::warp_perlin(valley, seed.next(), 100, 1, 150.0);
    let valley = noises::warp_perlin(valley, seed.next(), 20, 1, 15.0);

    let top = noises::perlin_ridge_full(seed.next(), 150, 3, 2.45, 0.975, false);
    let top = noises::warp_perlin(top, seed.next(), 300, 1, 150.0);
    let top = noises::warp_perlin(top, seed.next(), 40, 2, 20.0);
    let top = noises::mul(
        noises::mul_const(top, 0.15),
        noises::clamp_map01(valley.clone(), 0.02, 0.1),
    );

    let surface = noises::mul_const(noises::perlin(seed.next(), 20, 3), 0.05);
    let surface = noises::warp_perlin(surface, seed.next(), 40, 2, 20.0);

    let cubic = noises::add_const(
        noises::mul_const(noises::cubic(seed.next(), 500, 1), 0.6),
        0.3,
    );
    let valley_base = noises::add(noises::mul(valley, cubic), top);
    let terraced = noises::terrace(valley_base, 0.9, 0.15, 0.35, 0.4, 4);
    let height = noises::mul_const(noises::add(terraced, surface), 0.475 * vertical_scale);

    make_scaled(
        TerrainType::Plateau,
        ground.clone(),
        height,
        noises::constant(EROSION_LEVEL_3_MID),
        noises::constant(WEIRDNESS_HIGH_SLICE_DESC_MID),
        cfg,
    )
}

fn make_hills1(
    seed: &mut Seed,
    ground: &Noise,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
) -> Populator {
    let h = noises::mul(
        noises::perlin(seed.next(), 200, 3),
        noises::alpha(noises::billow(seed.next(), 400, 3, 2.0, 0.5), 0.5),
    );
    let h = noises::warp_perlin(h, seed.next(), 30, 3, 20.0);
    let h = noises::warp_perlin(h, seed.next(), 400, 3, 200.0);
    let h = noises::mul_const(h, 0.6 * vertical_scale);

    make_scaled(
        TerrainType::Hills1,
        ground.clone(),
        h,
        noises::constant(EROSION_LEVEL_3_MID),
        noises::constant(WEIRDNESS_MID_SLICE_DESC_MID),
        cfg,
    )
}

fn make_hills2(
    seed: &mut Seed,
    ground: &Noise,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
) -> Populator {
    let h = noises::mul(
        noises::cubic(seed.next(), 128, 2),
        noises::alpha(noises::perlin(seed.next(), 32, 4), 0.075),
    );
    let h = noises::warp_perlin(h, seed.next(), 30, 3, 20.0);
    let h = noises::warp_perlin(h, seed.next(), 400, 3, 200.0);
    let h = noises::mul(
        h,
        noises::alpha(noises::perlin_ridge(seed.next(), 512, 2), 0.8),
    );
    let h = noises::mul_const(h, 0.55 * vertical_scale);

    make_scaled(
        TerrainType::Hills2,
        ground.clone(),
        h,
        noises::constant(EROSION_LEVEL_3_MID),
        noises::constant(WEIRDNESS_MID_SLICE_DESC_MID),
        cfg,
    )
}

fn make_dales(seed: &mut Seed, ground: &Noise, cfg: &TerrainTypeConfig) -> Populator {
    let h1 = noises::mul_const(
        noises::pow_curve(noises::billow(seed.next(), 300, 4, 4.0, 0.8), 0.5),
        0.75,
    );
    let h2 = noises::pow(noises::billow(seed.next(), 350, 3, 4.0, 0.8), 1.25);
    let sel = noises::clamp_map01(noises::perlin(seed.next(), 400, 1), 0.3, 0.6);
    let blended = noises::blend(sel, h1, h2, 0.4, 0.75, Interpolation::Linear);
    let h = noises::mul_const(
        noises::warp_perlin(noises::pow(blended, 1.125), seed.next(), 300, 1, 100.0),
        0.4,
    );
    make_scaled(
        TerrainType::Dales,
        ground.clone(),
        h,
        noises::constant(EROSION_LEVEL_4_MID),
        noises::constant(WEIRDNESS_MID_SLICE_DESC_MID),
        cfg,
    )
}

fn make_badlands(seed: &mut Seed, ground: &Noise, cfg: &TerrainTypeConfig) -> Populator {
    let mask = noises::clamp_map01(noises::perlin(seed.next(), 270, 3), 0.35, 0.65);
    let hills = noises::perlin_ridge(seed.next(), 275, 4);
    let hills = noises::warp_perlin(hills, seed.next(), 400, 2, 100.0);
    let hills = noises::warp_perlin(hills, seed.next(), 18, 1, 20.0);
    let hills = noises::mul(hills, mask);

    let mod1 = noises::mul_const(
        noises::warp_perlin(hills.clone(), seed.next(), 100, 1, 50.0),
        0.4,
    );
    let low = noises::add(
        noises::mul_const(
            noises::steps(hills.clone(), 4, 0.6, 0.7, Interpolation::Linear),
            0.6,
        ),
        mod1.clone(),
    );
    let high = noises::add(
        noises::mul_const(
            noises::steps(hills.clone(), 10, 0.6, 0.7, Interpolation::Linear),
            0.6,
        ),
        mod1,
    );
    let detail = noises::alpha(noises::add(low, high), 0.5);

    let mod2 = noises::mul(
        hills.clone(),
        noises::mul_const(noises::perlin(seed.next(), 200, 3), 0.4),
    );
    let shape = noises::mul_const(
        noises::add(
            noises::mul_const(
                noises::steps(hills, 4, 0.65, 0.75, Interpolation::Curve3),
                0.6,
            ),
            mod2,
        ),
        0.6,
    );
    let height = noises::add_const(noises::mul_const(noises::mul(shape, detail), 0.55), 0.025);

    make_scaled(
        TerrainType::Badlands,
        ground.clone(),
        height,
        noises::constant(EROSION_LEVEL_2_MID),
        noises::constant(WEIRDNESS_HIGH_SLICE_DESC_MID),
        cfg,
    )
}

fn make_torridonian(seed: &mut Seed, ground: &Noise, cfg: &TerrainTypeConfig) -> Populator {
    let plains = noises::perlin(seed.next(), 100, 3);
    let plains = noises::warp_perlin(plains, seed.next(), 300, 1, 150.0);
    let plains = noises::warp_perlin(plains, seed.next(), 20, 1, 40.0);
    let plains = noises::mul_const(plains, 0.15);

    let hills = noises::perlin(seed.next(), 150, 4);
    let hills = noises::warp_perlin(hills, seed.next(), 300, 1, 200.0);
    let hills = noises::warp_perlin(hills, seed.next(), 20, 2, 20.0);
    let hills = noises::boost(hills, 1);

    let sel = noises::perlin(seed.next(), 200, 3);
    let blended = noises::blend(sel, plains, hills, 0.6, 0.6, Interpolation::Linear);
    let terraced = noises::advanced_terrace(
        blended,
        noises::mul_const(noises::perlin(seed.next(), 120, 1), 0.25),
        noises::add_const(
            noises::mul_const(noises::perlin(seed.next(), 200, 1), 0.5),
            0.5,
        ),
        0.5,
        0.0,
        0.3,
        6,
        1,
    );
    let height = noises::mul_const(noises::boost(terraced, 1), 0.5);

    make_scaled(
        TerrainType::Torridonian,
        ground.clone(),
        height,
        noises::constant(EROSION_LEVEL_2_MID),
        noises::constant(WEIRDNESS_HIGH_SLICE_DESC_MID),
        cfg,
    )
}

fn make_mountains1(
    seed: &mut Seed,
    ground: &Noise,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
    fancy: bool,
    legacy: bool,
    terrain_type: TerrainType,
) -> Populator {
    let scale_h = if legacy { 410 } else { 610 };
    let h = noises::mul(
        noises::perlin_ridge_full(seed.next(), scale_h, 4, 2.35, 1.15, false),
        noises::alpha(noises::perlin(seed.next(), 24, 4), 0.075),
    );
    let h = noises::warp_perlin(h, seed.next(), 350, 1, 150.0);
    let h = if fancy { make_fancy(seed, h) } else { h };
    let mult = if legacy { 0.7 } else { 1.3 } * vertical_scale;
    let h = noises::mul_const(h, mult);

    make_scaled(
        terrain_type,
        ground.clone(),
        h,
        noises::constant(EROSION_LEVEL_0_MID),
        noises::constant(WEIRDNESS_PEAK_MID),
        cfg,
    )
}

fn make_mountains2(
    seed: &mut Seed,
    ground: &Noise,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
    fancy: bool,
) -> Populator {
    let cell = noises::worley_edge(
        seed.next(),
        360,
        EdgeFunction::Distance2,
        DistanceFunction::Euclidean,
    );
    let cell = noises::clamp_noise(noises::mul_const(cell, 1.2), 0.0, 1.0);
    let cell = noises::warp_perlin(cell, seed.next(), 200, 2, 100.0);
    let h = noises::mul(
        noises::mul(
            noises::clamp_noise(cell, 0.0, 1.0),
            noises::alpha(noises::perlin(seed.next(), 10, 1), 0.025),
        ),
        noises::alpha(noises::perlin_ridge(seed.next(), 125, 4), 0.37),
    );
    let h = noises::pow(h, 1.1);
    let h = if fancy { make_fancy(seed, h) } else { h };
    let h = noises::mul_const(h, 0.645 * vertical_scale);

    make_scaled(
        TerrainType::Mountains2,
        ground.clone(),
        h,
        noises::constant(EROSION_LEVEL_1_MID),
        noises::constant(WEIRDNESS_PEAK_MID),
        cfg,
    )
}

fn make_mountains3(
    seed: &mut Seed,
    ground: &Noise,
    cfg: &TerrainTypeConfig,
    vertical_scale: f32,
    fancy: bool,
    legacy: bool,
) -> Populator {
    let scale_h = if legacy { 400 } else { 600 };
    let cell = noises::worley_edge(
        seed.next(),
        scale_h,
        EdgeFunction::Distance2,
        DistanceFunction::Euclidean,
    );
    let cell = noises::clamp_noise(noises::mul_const(cell, 1.2), 0.0, 1.0);
    let cell = noises::warp_perlin(cell, seed.next(), 200, 2, 100.0);
    let mountains = noises::mul(
        noises::mul(
            noises::clamp_noise(cell, 0.0, 1.0),
            noises::alpha(noises::perlin(seed.next(), 10, 1), 0.025),
        ),
        noises::alpha(noises::perlin_ridge(seed.next(), 125, 4), 0.37),
    );
    let mountains = noises::pow(mountains, 1.1);
    let h = noises::advanced_terrace(
        mountains,
        noises::mul_const(noises::perlin(seed.next(), 50, 1), 0.5),
        noises::clamp_map01(noises::perlin(seed.next(), 100, 1), 0.5, 0.95),
        0.45,
        0.2,
        0.45,
        24,
        1,
    );
    let h = if fancy { make_fancy(seed, h) } else { h };
    let mult = if legacy { 0.645 } else { 1.185 } * vertical_scale;
    let h = noises::mul_const(h, mult);

    make_scaled(
        TerrainType::Mountains3,
        ground.clone(),
        h,
        noises::constant(EROSION_LEVEL_0_MID),
        noises::constant(WEIRDNESS_PEAK_MID),
        cfg,
    )
}

fn make_volcano(
    seed: &mut Seed,
    region: &RegionConfig,
    levels: Levels,
    cfg: &TerrainTypeConfig,
) -> Populator {
    let h = cfg.horizontal_scale.max(0.01);
    let scaled = (cfg.horizontal_scale - 1.0).abs() > 1e-6;
    let region_warp = Domain::domain_warp(
        region.warp_x.clone(),
        region.warp_z.clone(),
        noises::constant(region.warp_strength),
    );

    let height_lookup = noises::map_range(noises::perlin(seed.next(), 2, 1), 0.45, 0.65);
    let height_noise = noises::warp(
        noises::worley_lookup(
            region.seed,
            region.scale,
            DistanceFunction::Euclidean,
            height_lookup,
        ),
        region_warp.clone(),
    );

    let mut cone = noises::worley_edge(
        region.seed,
        region.scale,
        EdgeFunction::Distance2Div,
        DistanceFunction::Euclidean,
    );
    if scaled {
        cone = noises::clamp_noise(noises::mul_const(cone, 1.0 / h), 0.0, 1.0);
    }
    cone = noises::invert(cone);
    cone = noises::warp(cone, region_warp);
    cone = noises::pow_curve(cone, 11.0);
    cone = noises::clamp_map01(cone, 0.475, 1.0);
    cone = noises::gradient(cone, 0.0, 0.5, 0.5);
    cone = noises::warp_perlin(cone, seed.next(), round(15.0 * h).max(1), 2, 10.0 * h);
    cone = noises::mul(cone, height_noise.clone());

    let lowlands = noises::mul_const(
        noises::warp_perlin(
            noises::perlin_ridge(seed.next(), round(150.0 * h).max(1), 3),
            seed.next(),
            round(30.0 * h).max(1),
            1,
            30.0 * h,
        ),
        0.1,
    );

    Populator::Volcano {
        cone,
        height_noise,
        lowlands,
        bias: levels.ground,
        base_scale: cfg.base_scale,
        vertical_scale: cfg.vertical_scale,
        weight: cfg.weight,
    }
}

fn make_deep_ocean(seed: &mut Seed, levels: Levels, props: &WorldProperties) -> Populator {
    let sea = levels.water;
    let hills = noises::add(
        noises::mul_const(noises::perlin(seed.next(), 150, 3), 0.7 * sea),
        noises::mul_const(noises::perlin(seed.next(), 200, 1), 0.2 * sea),
    );
    let canyons = noises::add(
        noises::mul_const(
            noises::invert(noises::pow_curve(noises::perlin(seed.next(), 150, 4), 0.2)),
            0.7 * sea,
        ),
        noises::mul_const(noises::perlin(seed.next(), 170, 1), 0.15 * sea),
    );
    let sel = noises::perlin(seed.next(), 500, 1);
    let mut h = noises::warp_perlin(
        noises::blend(sel, hills, canyons, 0.6, 0.65, Interpolation::Linear),
        seed.next(),
        50,
        2,
        50.0,
    );
    let depth_scale = props.ocean_depth as f32 / 64.0;
    if (depth_scale - 1.0).abs() > 1e-6 {
        h = noises::add_const(noises::mul_const(h, depth_scale), sea * (1.0 - depth_scale));
    }
    Populator::Ocean {
        terrain_type: TerrainType::DeepOcean,
        height: h,
        min_height: props.ocean_floor(&levels),
    }
}

fn combine_mixable(
    seed: &mut Seed,
    levels: Levels,
    region_scale: i32,
    mixable: &[Populator],
) -> Vec<Populator> {
    let mut out = Vec::with_capacity(mixable.len() + mixable.len() * mixable.len() / 2);
    out.extend(mixable.iter().cloned());
    let pair_scale = (region_scale / 2).max(4);
    let warp_scale = (pair_scale / 2).max(2);
    let base = noises::constant(levels.ground);

    for i in 0..mixable.len() {
        for j in (i + 1)..mixable.len() {
            if let (
                Populator::Terrain {
                    terrain_type: t1,
                    height: h1,
                    erosion: e1,
                    weirdness: w1,
                    weight: wt1,
                    ..
                },
                Populator::Terrain {
                    height: h2,
                    erosion: e2,
                    weirdness: w2,
                    weight: wt2,
                    ..
                },
            ) = (&mixable[i], &mixable[j])
            {
                let selector = noises::warp_perlin(
                    noises::perlin(seed.next(), pair_scale, 1),
                    seed.next(),
                    warp_scale,
                    2,
                    warp_scale as f32,
                );
                let height = noises::max(
                    noises::blend(
                        selector.clone(),
                        h1.clone(),
                        h2.clone(),
                        0.5,
                        0.25,
                        Interpolation::Linear,
                    ),
                    noises::constant(0.0),
                );
                let erosion = noises::blend(
                    selector.clone(),
                    e1.clone(),
                    e2.clone(),
                    0.5,
                    0.25,
                    Interpolation::Linear,
                );
                let weirdness = noises::threshold(selector, w1.clone(), w2.clone(), 0.5);
                out.push(Populator::Terrain {
                    terrain_type: *t1,
                    base: base.clone(),
                    height,
                    erosion,
                    weirdness,
                    base_scale: 1.0,
                    height_scale: 1.0,
                    weight: (wt1 + wt2) * 0.5,
                });
            }
        }
    }
    out
}

/// Weighted region populator selector (`RegionSelector.java`).
struct RegionSelector {
    nodes: Vec<Populator>,
}

impl RegionSelector {
    fn new(populators: Vec<Populator>) -> Self {
        let smallest = populators
            .iter()
            .map(Populator::weight)
            .filter(|&w| w > 0.0)
            .fold(f32::MAX, f32::min);
        let mut nodes = Vec::new();
        if smallest < f32::MAX {
            for pop in populators {
                let w = pop.weight();
                if w > 0.0 {
                    let count = (w / smallest).round().max(1.0) as usize;
                    for _ in 0..count {
                        nodes.push(pop.clone());
                    }
                }
            }
        }
        Self { nodes }
    }

    fn apply(&self, cell: &mut Cell, x: f32, z: f32) {
        if self.nodes.is_empty() {
            return;
        }
        let max_idx = (self.nodes.len() - 1) as f32;
        let idx = (round(cell.terrain_region_id * max_idx) as usize).min(self.nodes.len() - 1);
        self.nodes[idx].apply(cell, x, z);
    }
}

/// Complete `ReTerraForged` 0.0.36 terrain height & landform evaluator (`Heightmap.java`).
pub struct TerrainGraph {
    region: RegionModule,
    border: Populator,
    regions: RegionSelector,
    mountain_shape: Noise,
    mountains: Populator,
    deep_ocean: Populator,
    shallow_ocean: Populator,
    coast: Populator,
    beach_noise: Noise,
    control_points: ControlPoints,
    terrain_frequency: f32,
    levels: Levels,
}

impl TerrainGraph {
    #[expect(clippy::too_many_lines)]
    #[must_use]
    pub fn new(
        seed: &mut Seed,
        terrain: &TerrainSettings,
        properties: &WorldProperties,
        control_points: ControlPoints,
    ) -> Self {
        let levels = properties.levels();
        let ground = noises::constant(levels.ground);
        let beach_noise =
            noises::mul_const(noises::perlin2(seed.next(), 20, 1), levels.scale_f32(5));

        let mut region_warp_seed = seed.offset(8934);
        let region_config = RegionConfig {
            seed: seed.root().wrapping_add(789_124),
            scale: terrain.terrain_region_size.max(64),
            warp_x: noises::simplex(region_warp_seed.next(), 400, 1),
            warp_z: noises::simplex(region_warp_seed.next(), 400, 1),
            warp_strength: 200.0,
        };
        let region = RegionModule::new(&region_config);

        let mut mountain_seed = seed.offset(terrain.terrain_seed_offset);
        let mountain_edge_scale = if terrain.legacy_mountain_scaling {
            1000
        } else {
            2250
        };
        let mut mountain_shape = noises::worley_edge(
            mountain_seed.next(),
            mountain_edge_scale,
            EdgeFunction::Distance2Add,
            DistanceFunction::Euclidean,
        );
        mountain_shape = noises::warp_perlin(mountain_shape, mountain_seed.next(), 333, 2, 250.0);
        mountain_shape = noises::curve(mountain_shape, Interpolation::Curve3);
        mountain_shape = noises::clamp_map01(mountain_shape, 0.0, 0.9);
        mountain_shape = noises::horizontal(mountain_shape, terrain.mountains.horizontal_scale);

        let mut terrain_seed = seed.offset(terrain.terrain_seed_offset);
        let v_scale = terrain.global_vertical_scale;
        let fancy = terrain.fancy_mountains;
        let legacy = terrain.legacy_mountain_scaling;

        let mixable_raw = vec![
            make_steppe(&mut terrain_seed, &ground, &terrain.steppe),
            make_plains_impl(
                &mut terrain_seed,
                &ground,
                terrain.plains.horizontal_scale,
                &terrain.plains,
                v_scale,
                TerrainType::Plains,
            ),
            make_dales(&mut terrain_seed, &ground, &terrain.dales),
            make_hills1(&mut terrain_seed, &ground, &terrain.hills, v_scale),
            make_hills2(&mut terrain_seed, &ground, &terrain.hills, v_scale),
            make_torridonian(&mut terrain_seed, &ground, &terrain.torridonian),
            make_plateau(&mut terrain_seed, &ground, &terrain.plateau, v_scale),
            make_badlands(&mut terrain_seed, &ground, &terrain.badlands),
        ];
        let mixable: Vec<Populator> = mixable_raw
            .into_iter()
            .filter(|p| p.weight() > 0.0)
            .collect();

        let unmixable = vec![
            make_badlands(&mut terrain_seed, &ground, &terrain.badlands),
            make_mountains1(
                &mut terrain_seed,
                &ground,
                &terrain.mountains,
                v_scale,
                fancy,
                legacy,
                TerrainType::Mountains1,
            ),
            make_mountains2(
                &mut terrain_seed,
                &ground,
                &terrain.mountains,
                v_scale,
                fancy,
            ),
            make_mountains3(
                &mut terrain_seed,
                &ground,
                &terrain.mountains,
                v_scale,
                fancy,
                legacy,
            ),
            make_volcano(&mut terrain_seed, &region_config, levels, &terrain.volcano),
        ];

        let mut all_regions =
            combine_mixable(&mut terrain_seed, levels, region_config.scale, &mixable);
        all_regions.extend(unmixable.into_iter().filter(|p| p.weight() > 0.0));
        let mut shuffle_rng = JavaRandom::new(i64::from(terrain_seed.next()));
        shuffle_rng.shuffle(&mut all_regions);
        let regions = RegionSelector::new(all_regions);

        let border = make_plains_impl(
            seed,
            &ground,
            terrain.plains.horizontal_scale,
            &terrain.steppe,
            v_scale,
            TerrainType::Plains,
        );

        let chain_v_scale = if legacy {
            v_scale
        } else {
            v_scale * terrain.mountains.vertical_scale
        };
        let mountains = make_mountains1(
            seed,
            &ground,
            &terrain.mountains,
            chain_v_scale,
            fancy,
            legacy,
            TerrainType::MountainChain,
        );

        let deep_ocean = make_deep_ocean(seed, levels, properties);
        let shallow_ocean = Populator::Ocean {
            terrain_type: TerrainType::ShallowOcean,
            height: noises::constant(levels.water(-7)),
            min_height: 0.0,
        };
        let coast = Populator::Ocean {
            terrain_type: TerrainType::Coast,
            height: noises::constant(levels.water),
            min_height: 0.0,
        };

        Self {
            region,
            border,
            regions,
            mountain_shape,
            mountains,
            deep_ocean,
            shallow_ocean,
            coast,
            beach_noise,
            control_points,
            terrain_frequency: 1.0 / terrain.global_horizontal_scale.max(0.01),
            levels,
        }
    }

    fn apply_region_blend(&self, cell: &mut Cell, x: f32, z: f32) {
        let a = cell.terrain_region_edge;
        if a <= 0.0 {
            self.border.apply(cell, x, z);
        } else if a >= 1.0 {
            self.regions.apply(cell, x, z);
        } else {
            self.border.apply(cell, x, z);
            let lo_h = cell.height;
            let lo_e = cell.erosion;
            let lo_w = cell.weirdness;
            self.regions.apply(cell, x, z);
            cell.height = lerp(lo_h, cell.height, a);
            cell.erosion = lerp(lo_e, cell.erosion, a);
            cell.weirdness = lerp(lo_w, cell.weirdness, a);
        }
    }

    fn apply_land(&self, cell: &mut Cell, x: f32, z: f32) {
        const BLEND_LO: f32 = 0.3;
        const BLEND_HI: f32 = 0.8;
        const BLEND_RANGE: f32 = 0.5;
        const MIDPOINT: f32 = 0.5875;

        let select = self.mountain_shape.compute(x, z, 0);
        if select < BLEND_LO {
            self.apply_region_blend(cell, x, z);
        } else if select > BLEND_HI {
            self.mountains.apply(cell, x, z);
        } else {
            let a = (select - BLEND_LO) / BLEND_RANGE;
            self.apply_region_blend(cell, x, z);
            let lo_h = cell.height;
            let lo_e = cell.erosion;
            let lo_w = cell.weirdness;
            let lo_t = cell.terrain;
            self.mountains.apply(cell, x, z);
            cell.height = lerp(lo_h, cell.height, a);
            cell.erosion = lerp(lo_e, cell.erosion, a);
            cell.weirdness = lerp(lo_w, cell.weirdness, a);
            if select < MIDPOINT {
                cell.terrain = lo_t;
            }
        }
    }

    fn apply_oceans(&self, cell: &mut Cell, x: f32, z: f32) {
        let s = cell.continent_edge;
        let lo = self.control_points.deep_ocean;
        let mid = self.control_points.shallow_ocean;
        let hi = self.control_points.coast;
        if s < lo {
            self.deep_ocean.apply(cell, x, z);
        } else if s > hi {
            self.coast.apply(cell, x, z);
        } else if s < mid {
            self.deep_ocean.apply(cell, x, z);
            let h0 = cell.height;
            self.shallow_ocean.apply(cell, x, z);
            let t = Interpolation::Curve3.apply(alpha(s, lo, mid));
            cell.height = lerp(h0, cell.height, t);
        } else {
            self.shallow_ocean.apply(cell, x, z);
            let h0 = cell.height;
            self.coast.apply(cell, x, z);
            let t = Interpolation::Curve3.apply(alpha(s, mid, hi));
            cell.height = lerp(h0, cell.height, t);
        }
    }

    /// Evaluates region + landforms + tectonic mountain chains + ocean shelves on `cell`
    /// (assuming `continent.apply(cell, x, z)` has already populated `continent_*`).
    pub fn apply(&self, cell: &mut Cell, x: f32, z: f32) {
        cell.terrain = TerrainType::Flats;
        cell.beach_noise = self.beach_noise.compute(x, z, 0);
        self.region.apply(cell, x, z);

        let tx = x * self.terrain_frequency;
        let tz = z * self.terrain_frequency;

        let s = cell.continent_edge;
        let lo = self.control_points.shallow_ocean;
        let hi = self.control_points.inland;
        if s < lo {
            self.apply_oceans(cell, tx, tz);
        } else if s > hi {
            self.apply_land(cell, tx, tz);
        } else {
            self.apply_oceans(cell, tx, tz);
            let h0 = cell.height;
            self.apply_land(cell, tx, tz);
            let t = alpha(s, lo, hi);
            cell.height = lerp(h0, cell.height, t);
        }

        if !cell.height.is_finite() {
            cell.height = self.levels.water;
        }
        if !cell.river_mask.is_finite() {
            cell.river_mask = 1.0;
        }
        if !cell.erosion.is_finite() {
            cell.erosion = 0.0;
        }
        if !cell.weirdness.is_finite() {
            cell.weirdness = 0.0;
        }
    }

    /// River & wetland climate parameter adjustments (`Heightmap.applyClimate`).
    pub fn apply_river_climate_hooks(&self, cell: &mut Cell) {
        if cell.river_mask < 0.675 {
            cell.erosion = 0.445;
            cell.weirdness = 0.34;
        }
        if cell.terrain.is_river() {
            cell.erosion = -0.05;
            cell.weirdness = -0.03;
        } else if cell.terrain.is_lake() && cell.height < self.levels.water {
            cell.erosion = EROSION_LEVEL_4_MID;
            cell.weirdness = -0.03;
        } else if cell.terrain.is_wetland() {
            cell.erosion = EROSION_LEVEL_6_MID;
            cell.weirdness = 0.0;
        }
    }
}
