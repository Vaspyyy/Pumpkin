//! `ReTerraForged` 0.0.36 preset definitions (`data/worldgen/preset/settings/*`).
//!
//! Includes both `Preset::rtf_default()` (verbatim `ReTerraForged` 0.0.36 defaults for 320-tall worlds)
//! and `Preset::titanic_1024()` (scaled natively for `PunyPumpkin`'s 1,024-tall Overworld and
//! Horizon Client's 256-512+ chunk Vulkan far-LODs).

use crate::cell::{ControlPoints, Levels};
use crate::noise::{Noise, clamp, noises};

#[derive(Clone, Debug)]
pub struct ContinentSettings {
    pub continent_scale: i32,
    pub continent_jitter: f32,
    pub continent_skipping: f32,
    pub continent_size_variance: f32,
    pub continent_noise_octaves: i32,
    pub continent_noise_gain: f32,
    pub continent_noise_lacunarity: f32,
}

impl Default for ContinentSettings {
    fn default() -> Self {
        Self {
            continent_scale: 3000,
            continent_jitter: 0.7,
            continent_skipping: 0.25,
            continent_size_variance: 0.25,
            continent_noise_octaves: 5,
            continent_noise_gain: 0.26,
            continent_noise_lacunarity: 4.33,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WorldProperties {
    pub world_height: i32,
    /// Vertical height normalization scale (`Levels.world_height`).
    /// Standard RTF uses `min(world_height, 256) = 256`; for our 1,024-tall Overworld,
    /// setting `terrain_scaler = 512` gives towering 450-650m alpine ranges while preserving
    /// every single `ReTerraForged` normalized ratio (beaches, foothills, valleys, plateaus, snowlines).
    pub terrain_scaler: i32,
    pub world_depth: i32,
    pub sea_level: i32,
    pub ocean_depth: i32,
    pub lava_level: i32,
}

impl Default for WorldProperties {
    fn default() -> Self {
        Self {
            world_height: 320,
            terrain_scaler: 256,
            world_depth: 64,
            sea_level: 63,
            ocean_depth: 64,
            lava_level: -54,
        }
    }
}

impl WorldProperties {
    #[must_use]
    pub fn levels(&self) -> Levels {
        Levels::new(self.terrain_scaler, self.sea_level)
    }

    #[must_use]
    pub fn ocean_floor(&self, levels: &Levels) -> f32 {
        if self.ocean_depth <= 64 {
            0.0
        } else {
            let floor_y = (-self.world_depth + 24).max(self.lava_level + 8);
            floor_y.min(0) as f32 / levels.world_height as f32
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TerrainTypeConfig {
    pub weight: f32,
    pub base_scale: f32,
    pub vertical_scale: f32,
    pub horizontal_scale: f32,
}

impl TerrainTypeConfig {
    #[must_use]
    pub const fn weighted(weight: f32) -> Self {
        Self {
            weight,
            base_scale: 1.0,
            vertical_scale: 1.0,
            horizontal_scale: 1.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TerrainSettings {
    pub terrain_seed_offset: i32,
    pub terrain_region_size: i32,
    pub global_vertical_scale: f32,
    pub global_horizontal_scale: f32,
    pub fancy_mountains: bool,
    pub legacy_mountain_scaling: bool,
    pub steppe: TerrainTypeConfig,
    pub plains: TerrainTypeConfig,
    pub hills: TerrainTypeConfig,
    pub dales: TerrainTypeConfig,
    pub plateau: TerrainTypeConfig,
    pub badlands: TerrainTypeConfig,
    pub torridonian: TerrainTypeConfig,
    pub mountains: TerrainTypeConfig,
    pub volcano: TerrainTypeConfig,
}

impl Default for TerrainSettings {
    fn default() -> Self {
        Self {
            terrain_seed_offset: 0,
            terrain_region_size: 1200,
            global_vertical_scale: 0.98,
            global_horizontal_scale: 1.0,
            fancy_mountains: true,
            legacy_mountain_scaling: true,
            steppe: TerrainTypeConfig::weighted(1.0),
            plains: TerrainTypeConfig::weighted(2.0),
            hills: TerrainTypeConfig::weighted(2.0),
            dales: TerrainTypeConfig::weighted(1.5),
            plateau: TerrainTypeConfig::weighted(1.5),
            badlands: TerrainTypeConfig::weighted(1.0),
            torridonian: TerrainTypeConfig::weighted(2.0),
            mountains: TerrainTypeConfig::weighted(2.5),
            volcano: TerrainTypeConfig::weighted(5.0),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RiverProfile {
    pub bed_depth: i32,
    pub min_bank_height: i32,
    pub max_bank_height: i32,
    pub bank_width: i32,
    pub bed_width: i32,
    pub fade: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct LakeSettings {
    pub chance: f32,
    pub min_start_distance: f32,
    pub max_start_distance: f32,
    pub depth: i32,
    pub size_min: i32,
    pub size_max: i32,
    pub min_bank_height: i32,
    pub max_bank_height: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct WetlandSettings {
    pub chance: f32,
    pub size_min: i32,
    pub size_max: i32,
}

#[derive(Clone, Debug)]
pub struct RiverSettings {
    pub seed_offset: i32,
    pub river_count: i32,
    pub branch_size_from_main: bool,
    pub valley_width: f32,
    pub valley_slope: i32,
    pub valley_follows_meanders: bool,
    pub gorge_chance: f32,
    pub main_rivers: RiverProfile,
    pub branch_rivers: RiverProfile,
    pub lakes: LakeSettings,
    pub wetlands: WetlandSettings,
}

impl Default for RiverSettings {
    fn default() -> Self {
        Self {
            seed_offset: 0,
            river_count: 8,
            branch_size_from_main: true,
            valley_width: 1.0,
            valley_slope: 90,
            valley_follows_meanders: false,
            gorge_chance: 0.25,
            main_rivers: RiverProfile {
                bed_depth: 5,
                min_bank_height: 2,
                max_bank_height: 6,
                bank_width: 20,
                bed_width: 8,
                fade: 0.75,
            },
            branch_rivers: RiverProfile {
                bed_depth: 4,
                min_bank_height: 1,
                max_bank_height: 4,
                bank_width: 14,
                bed_width: 5,
                fade: 0.975,
            },
            lakes: LakeSettings {
                chance: 0.3,
                min_start_distance: 0.0,
                max_start_distance: 0.0,
                depth: 10,
                size_min: 75,
                size_max: 150,
                min_bank_height: 2,
                max_bank_height: 10,
            },
            wetlands: WetlandSettings {
                chance: 0.6,
                size_min: 175,
                size_max: 225,
            },
        }
    }
}

impl RiverSettings {
    #[must_use]
    pub fn valley_slope_gradient(&self) -> f32 {
        if self.valley_slope >= 90 {
            0.0
        } else {
            (self.valley_slope.max(1) as f32).to_radians().tan()
        }
    }

    #[must_use]
    pub fn gorge_chance_percent(&self) -> i32 {
        crate::noise::round(clamp(self.gorge_chance, 0.0, 0.95) * 100.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RangeValue {
    pub seed_offset: i32,
    pub scale: i32,
    pub falloff: i32,
    pub min: f32,
    pub max: f32,
    pub bias: f32,
}

impl RangeValue {
    #[must_use]
    pub fn apply(&self, noise: Noise) -> Noise {
        let lo = clamp(self.min.min(self.max), 0.0, 1.0);
        let hi = clamp(self.min.max(self.max), lo, 1.0);
        let b = clamp(self.bias, -1.0, 1.0) * 0.5;
        let shifted = if b.abs() > 1e-6 {
            noises::add_const(noise, b)
        } else {
            noise
        };
        noises::clamp_noise(shifted, lo, hi)
    }
}

#[derive(Clone, Debug)]
pub struct ClimateSettings {
    pub temperature: RangeValue,
    pub moisture: RangeValue,
    pub biome_size: i32,
    pub macro_noise_size: i32,
    pub biome_warp_scale: i32,
    pub biome_warp_strength: i32,
    pub edge_scale: i32,
    pub edge_octaves: i32,
    pub edge_gain: f32,
    pub edge_lacunarity: f32,
    pub edge_strength: i32,
    pub swamp_basins: f32,
}

impl Default for ClimateSettings {
    fn default() -> Self {
        Self {
            temperature: RangeValue {
                seed_offset: 0,
                scale: 6,
                falloff: 2,
                min: 0.0,
                max: 0.98,
                bias: 0.05,
            },
            moisture: RangeValue {
                seed_offset: 0,
                scale: 6,
                falloff: 1,
                min: 0.0,
                max: 1.0,
                bias: 0.0,
            },
            biome_size: 225,
            macro_noise_size: 8,
            biome_warp_scale: 150,
            biome_warp_strength: 80,
            edge_scale: 24,
            edge_octaves: 2,
            edge_gain: 0.5,
            edge_lacunarity: 2.65,
            edge_strength: 14,
            swamp_basins: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ErosionSettings {
    pub droplets_per_chunk: i32,
    pub droplet_lifetime: i32,
    pub droplet_volume: f32,
    pub droplet_velocity: f32,
    pub erosion_rate: f32,
    pub deposit_rate: f32,
    pub legacy_min_capacity: bool,
}

impl Default for ErosionSettings {
    fn default() -> Self {
        Self {
            droplets_per_chunk: 135,
            droplet_lifetime: 12,
            droplet_volume: 0.7,
            droplet_velocity: 0.7,
            erosion_rate: 0.5,
            deposit_rate: 0.5,
            legacy_min_capacity: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SmoothingSettings {
    pub iterations: i32,
    pub smoothing_radius: f32,
    pub smoothing_rate: f32,
}

impl Default for SmoothingSettings {
    fn default() -> Self {
        Self {
            iterations: 1,
            smoothing_radius: 1.8,
            smoothing_rate: 0.9,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SurfaceErosionSettings {
    pub rock_variance: i32,
    pub rock_min: i32,
    pub dirt_variance: i32,
    pub dirt_min: i32,
    pub rock_steepness: f32,
    pub dirt_steepness: f32,
    pub scree_steepness: f32,
    pub strata_region_size: i32,
    pub snow_line: i32,
    pub snow_variation: i32,
}

impl Default for SurfaceErosionSettings {
    fn default() -> Self {
        Self {
            rock_variance: 30,
            rock_min: 140,
            dirt_variance: 40,
            dirt_min: 95,
            rock_steepness: 0.65,
            dirt_steepness: 0.475,
            scree_steepness: 0.4,
            strata_region_size: 600,
            snow_line: -1,
            snow_variation: 12,
        }
    }
}

/// Complete `ReTerraForged` worldgen preset.
#[derive(Clone, Debug, Default)]
pub struct Preset {
    pub continent: ContinentSettings,
    pub control_points: ControlPoints,
    pub properties: WorldProperties,
    pub terrain: TerrainSettings,
    pub rivers: RiverSettings,
    pub climate: ClimateSettings,
    pub erosion: ErosionSettings,
    pub smoothing: SmoothingSettings,
    pub surface: SurfaceErosionSettings,
}

impl Preset {
    /// Verbatim `ReTerraForged` 0.0.36 defaults (320-tall Overworld, 256 terrain scaler).
    #[must_use]
    pub fn rtf_default() -> Self {
        Self::default()
    }

    /// `ReTerraForged` 0.0.36 natively scaled for `PunyPumpkin`'s 1,024-tall Overworld
    /// (`min_y = -64, height = 1024, max_y = 959, cloud_height = 560.33`) and
    /// Horizon Client's 256-512+ chunk Vulkan far-LODs.
    #[must_use]
    pub fn titanic_1024() -> Self {
        let mut terrain = TerrainSettings {
            terrain_region_size: 1500,
            global_horizontal_scale: 1.25,
            global_vertical_scale: 1.02,
            legacy_mountain_scaling: false,
            ..TerrainSettings::default()
        };
        terrain.mountains.weight = 3.0;
        terrain.mountains.vertical_scale = 0.95;
        terrain.volcano.vertical_scale = 1.15;

        let mut rivers = RiverSettings {
            river_count: 10,
            valley_width: 1.15,
            main_rivers: RiverProfile {
                bed_depth: 6,
                min_bank_height: 2,
                max_bank_height: 7,
                bank_width: 28,
                bed_width: 11,
                fade: 0.75,
            },
            branch_rivers: RiverProfile {
                bed_depth: 5,
                min_bank_height: 1,
                max_bank_height: 5,
                bank_width: 18,
                bed_width: 7,
                fade: 0.975,
            },
            ..RiverSettings::default()
        };
        rivers.lakes.size_min = 90;
        rivers.lakes.size_max = 180;

        Self {
            continent: ContinentSettings {
                continent_scale: 3600,
                ..ContinentSettings::default()
            },
            control_points: ControlPoints::default(),
            properties: WorldProperties {
                world_height: 960,
                terrain_scaler: 512,
                world_depth: 64,
                sea_level: 63,
                ocean_depth: 64,
                lava_level: -54,
            },
            terrain,
            rivers,
            climate: ClimateSettings {
                biome_size: 280,
                ..ClimateSettings::default()
            },
            erosion: ErosionSettings::default(),
            smoothing: SmoothingSettings::default(),
            surface: SurfaceErosionSettings {
                snow_line: 250,
                snow_variation: 22,
                ..SurfaceErosionSettings::default()
            },
        }
    }
}
