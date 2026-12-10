//! Real `ReTerraForged` 0.0.36 Overworld terrain wrapper for `PunyPumpkin` (1,024-block tall world).
//!
//! Delegates 100% of terrain, river network, lake, wetland, climate, hydraulic droplet erosion,
//! smoothing, steepness, and geological strata evaluation to the shared pure-Rust
//! `pumpkin_reterraforged::RtfWorld` crate — identical bit-for-bit to Horizon Client's
//! 256-512+ chunk Vulkan far-LOD generator.

use std::sync::Arc;

use pumpkin_data::{Block, BlockStateId, chunk::Biome};
use pumpkin_reterraforged::cell::{BiomeType, TerrainType};
use pumpkin_reterraforged::strata::{RockKind, SurfaceKind};
use pumpkin_reterraforged::{RtfColumn, RtfWorld};

/// Standard Overworld sea level.
pub const SEA_LEVEL: i32 = 63;
/// Deep underground lava lake level.
pub const DEEP_LAVA_LEVEL: i32 = -54;

/// Per-column terrain sample produced by [`ContinentalTerrain::sample_column`].
#[derive(Clone, Copy, Debug)]
pub struct ColumnSample {
    /// Final solid surface Y coordinate (inclusive top solid block).
    pub surface_y: i32,
    /// True in ocean basins (`surface_y < SEA_LEVEL`).
    pub is_ocean: bool,
    /// True inside a river or lake channel.
    pub is_river: bool,
    /// Altitude-cooled climate temperature in `[0.0, 1.0]`.
    pub temperature: f32,
    /// Continentality-modulated climate moisture in `[0.0, 1.0]`.
    pub moisture: f32,
    /// Chosen vanilla biome ID matching `ReTerraForged` climate, altitude, coast, and river.
    pub biome_id: u8,
    /// Full underlying `ReTerraForged` column metadata.
    pub rtf: RtfColumn,
}

impl ColumnSample {
    #[inline]
    #[must_use]
    fn from_rtf(rtf: RtfColumn, x: i32, z: i32) -> Self {
        let is_ocean = rtf.terrain.is_ocean()
            || (rtf.surface_y < SEA_LEVEL && !rtf.terrain.is_river() && !rtf.terrain.is_lake());
        let is_river = rtf.terrain.is_river() || rtf.terrain.is_lake();
        let biome_id = choose_vanilla_biome(&rtf, x, z);
        Self {
            surface_y: rtf.surface_y,
            is_ocean,
            is_river,
            temperature: rtf.temperature,
            moisture: rtf.moisture,
            biome_id,
            rtf,
        }
    }
}

/// Resolved Minecraft block states for painting one column's surface & geological strata.
#[derive(Clone, Copy, Debug)]
pub struct SurfaceBlocks {
    pub top_id: BlockStateId,
    pub under_id: BlockStateId,
    pub deep_id: BlockStateId,
    pub underwater_id: BlockStateId,
    pub surface_depth: u8,
    pub use_strata_rock: bool,
    pub place_snow_layer: bool,
}

/// Thread-safe (`Send + Sync`) `ReTerraForged` 0.0.36 Overworld terrain generator for `PunyPumpkin`.
#[derive(Clone)]
pub struct ContinentalTerrain {
    seed: u64,
    world: Arc<RtfWorld>,
}

impl std::fmt::Debug for ContinentalTerrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContinentalTerrain")
            .field("seed", &self.seed)
            .finish_non_exhaustive()
    }
}

impl ContinentalTerrain {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            world: Arc::new(RtfWorld::new_titanic_1024(seed as i64)),
        }
    }

    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    #[must_use]
    pub fn world(&self) -> &RtfWorld {
        &self.world
    }

    /// Samples full post-erosion `ReTerraForged` column geology, elevation, and biome at `(x, z)`.
    #[must_use]
    pub fn sample_column(&self, x: i32, z: i32) -> ColumnSample {
        let rtf = self.world.sample_column(x, z);
        ColumnSample::from_rtf(rtf, x, z)
    }

    /// Returns the solid surface block Y at `(x, z)` for structure placement & height queries.
    #[must_use]
    pub fn surface_height(&self, x: i32, z: i32) -> i32 {
        self.world.sample_column(x, z).surface_y
    }

    /// Fills all 256 columns (`local_z * 16 + local_x`) of chunk `(chunk_x, chunk_z)` using
    /// a single tile cache lookup and thread-local scratch buffer.
    pub fn fill_chunk_columns(&self, chunk_x: i32, chunk_z: i32, out: &mut Vec<ColumnSample>) {
        let base_x = chunk_x << 4;
        let base_z = chunk_z << 4;
        let tile = self.world.get_tile(
            pumpkin_reterraforged::tile::block_to_tile(base_x),
            pumpkin_reterraforged::tile::block_to_tile(base_z),
        );
        out.clear();
        out.reserve(256);
        for lz in 0..16i32 {
            let wz = base_z + lz;
            for lx in 0..16i32 {
                let wx = base_x + lx;
                let rtf = self.world.column_from_tile(&tile, wx, wz);
                out.push(ColumnSample::from_rtf(rtf, wx, wz));
            }
        }
    }

    /// Evaluates fast dry 3D cave density (`< 0.0` carves air).
    #[inline]
    #[must_use]
    pub fn sample_cave_density(&self, x: i32, y: i32, z: i32, surface_y: i32) -> f32 {
        self.world.cave_density(x, y, z, surface_y)
    }

    /// Evaluates `ReTerraForged` `StrataRule` rock block at `(x, y, z)`.
    #[inline]
    #[must_use]
    pub fn rock_block_at(
        &self,
        x: i32,
        y: i32,
        z: i32,
        surface_y: i32,
        terrain: TerrainType,
    ) -> BlockStateId {
        rock_kind_to_state(self.world.rock_at(x, y, z, surface_y, terrain))
    }

    /// Resolves exact surface top/subsurface/underwater blocks from `ReTerraForged` surface rules.
    #[expect(clippy::too_many_lines)]
    #[must_use]
    pub fn surface_blocks(&self, col: &ColumnSample, x: i32, z: i32) -> SurfaceBlocks {
        let dirt = Block::DIRT.default_state.id;
        let sand = Block::SAND.default_state.id;
        let sandstone = Block::SANDSTONE.default_state.id;
        let gravel = Block::GRAVEL.default_state.id;
        let clay = Block::CLAY.default_state.id;
        let stone = Block::STONE.default_state.id;

        let underwater_id = if col.rtf.terrain.is_deep_ocean() {
            gravel
        } else if col.is_river {
            match fast_pos_hash(x >> 2, 0, z >> 2) % 3 {
                0 => clay,
                1 => gravel,
                _ => sand,
            }
        } else {
            sand
        };

        let place_snow_layer =
            col.rtf.has_snow && col.rtf.snow_layers > 0 && col.surface_y >= SEA_LEVEL;

        match col.rtf.surface {
            SurfaceKind::Grass => SurfaceBlocks {
                top_id: Block::GRASS_BLOCK.default_state.id,
                under_id: dirt,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
            },
            SurfaceKind::Podzol => SurfaceBlocks {
                top_id: Block::PODZOL.default_state.id,
                under_id: dirt,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
            },
            SurfaceKind::Mycelium => SurfaceBlocks {
                top_id: Block::MYCELIUM.default_state.id,
                under_id: dirt,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::Sand => SurfaceBlocks {
                top_id: sand,
                under_id: sand,
                deep_id: sandstone,
                underwater_id: sand,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
            },
            SurfaceKind::RedSand => SurfaceBlocks {
                top_id: Block::RED_SAND.default_state.id,
                under_id: Block::RED_SAND.default_state.id,
                deep_id: Block::RED_SANDSTONE.default_state.id,
                underwater_id: Block::RED_SAND.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::Gravel => SurfaceBlocks {
                top_id: gravel,
                under_id: gravel,
                deep_id: stone,
                underwater_id: gravel,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer,
            },
            SurfaceKind::Clay => SurfaceBlocks {
                top_id: clay,
                under_id: clay,
                deep_id: dirt,
                underwater_id: clay,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::CoarseDirt => SurfaceBlocks {
                top_id: Block::COARSE_DIRT.default_state.id,
                under_id: Block::COARSE_DIRT.default_state.id,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
            },
            SurfaceKind::SmoothSandstone => SurfaceBlocks {
                top_id: Block::SMOOTH_SANDSTONE.default_state.id,
                under_id: sandstone,
                deep_id: sandstone,
                underwater_id: sand,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::SmoothRedSandstone => SurfaceBlocks {
                top_id: Block::SMOOTH_RED_SANDSTONE.default_state.id,
                under_id: Block::RED_SANDSTONE.default_state.id,
                deep_id: Block::RED_SANDSTONE.default_state.id,
                underwater_id: Block::RED_SAND.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::SnowBlock => SurfaceBlocks {
                top_id: Block::SNOW_BLOCK.default_state.id,
                under_id: Block::SNOW_BLOCK.default_state.id,
                deep_id: stone,
                underwater_id: gravel,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::Rock(rock) => {
                let rock_id = rock_kind_to_state(rock);
                SurfaceBlocks {
                    top_id: rock_id,
                    under_id: rock_id,
                    deep_id: rock_id,
                    underwater_id,
                    surface_depth: 6,
                    use_strata_rock: true,
                    place_snow_layer,
                }
            }
            SurfaceKind::VolcanoMagma => SurfaceBlocks {
                top_id: Block::MAGMA_BLOCK.default_state.id,
                under_id: Block::BLACKSTONE.default_state.id,
                deep_id: Block::BASALT.default_state.id,
                underwater_id: Block::BLACKSTONE.default_state.id,
                surface_depth: 5,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::VolcanoBlackstone => SurfaceBlocks {
                top_id: Block::BLACKSTONE.default_state.id,
                under_id: Block::BLACKSTONE.default_state.id,
                deep_id: Block::BASALT.default_state.id,
                underwater_id: Block::BLACKSTONE.default_state.id,
                surface_depth: 5,
                use_strata_rock: false,
                place_snow_layer: false,
            },
            SurfaceKind::BadlandsTerracotta => SurfaceBlocks {
                top_id: Block::TERRACOTTA.default_state.id,
                under_id: Block::TERRACOTTA.default_state.id,
                deep_id: Block::TERRACOTTA.default_state.id,
                underwater_id: Block::RED_SAND.default_state.id,
                surface_depth: 12,
                use_strata_rock: true,
                place_snow_layer: false,
            },
        }
    }

    /// Finds a scenic, safe inland spawn position `(x, surface_y + 1, z)`.
    #[must_use]
    pub fn find_spawn_position(&self) -> (i32, i32, i32) {
        self.world.find_spawn_position()
    }
}

#[inline]
const fn rock_kind_to_state(rock: RockKind) -> BlockStateId {
    match rock {
        RockKind::Stone => Block::STONE.default_state.id,
        RockKind::Andesite => Block::ANDESITE.default_state.id,
        RockKind::Diorite => Block::DIORITE.default_state.id,
        RockKind::Granite => Block::GRANITE.default_state.id,
        RockKind::Tuff => Block::TUFF.default_state.id,
        RockKind::Calcite => Block::CALCITE.default_state.id,
        RockKind::Deepslate => Block::DEEPSLATE.default_state.id,
        RockKind::Sandstone => Block::SANDSTONE.default_state.id,
        RockKind::RedSandstone => Block::RED_SANDSTONE.default_state.id,
        RockKind::Terracotta => Block::TERRACOTTA.default_state.id,
        RockKind::OrangeTerracotta => Block::ORANGE_TERRACOTTA.default_state.id,
        RockKind::YellowTerracotta => Block::YELLOW_TERRACOTTA.default_state.id,
        RockKind::BrownTerracotta => Block::BROWN_TERRACOTTA.default_state.id,
        RockKind::RedTerracotta => Block::RED_TERRACOTTA.default_state.id,
        RockKind::WhiteTerracotta => Block::WHITE_TERRACOTTA.default_state.id,
        RockKind::LightGrayTerracotta => Block::LIGHT_GRAY_TERRACOTTA.default_state.id,
        RockKind::Basalt => Block::BASALT.default_state.id,
        RockKind::Blackstone => Block::BLACKSTONE.default_state.id,
        RockKind::Magma => Block::MAGMA_BLOCK.default_state.id,
        RockKind::Gravel => Block::GRAVEL.default_state.id,
        RockKind::Clay => Block::CLAY.default_state.id,
        RockKind::Dirt => Block::DIRT.default_state.id,
        RockKind::CoarseDirt => Block::COARSE_DIRT.default_state.id,
    }
}

#[expect(clippy::too_many_lines)]
fn choose_vanilla_biome(col: &RtfColumn, x: i32, z: i32) -> u8 {
    let temp = col.temperature;
    let moist = col.moisture;
    let y = col.surface_y;

    if col.terrain.is_ocean()
        || (y < SEA_LEVEL - 1 && !col.terrain.is_river() && !col.terrain.is_lake())
    {
        let deep = col.terrain.is_deep_ocean() || y < 44;
        return if temp < 0.20 {
            if deep {
                Biome::DEEP_FROZEN_OCEAN.id
            } else {
                Biome::FROZEN_OCEAN.id
            }
        } else if temp < 0.38 {
            if deep {
                Biome::DEEP_COLD_OCEAN.id
            } else {
                Biome::COLD_OCEAN.id
            }
        } else if temp < 0.65 {
            if deep {
                Biome::DEEP_OCEAN.id
            } else {
                Biome::OCEAN.id
            }
        } else if temp < 0.80 {
            if deep {
                Biome::DEEP_LUKEWARM_OCEAN.id
            } else {
                Biome::LUKEWARM_OCEAN.id
            }
        } else {
            Biome::WARM_OCEAN.id
        };
    }

    if col.terrain.is_river() || col.terrain.is_lake() {
        return if temp < 0.20 {
            Biome::FROZEN_RIVER.id
        } else {
            Biome::RIVER.id
        };
    }

    if col.terrain.is_wetland() {
        return if temp > 0.68 {
            Biome::MANGROVE_SWAMP.id
        } else {
            Biome::SWAMP.id
        };
    }

    if col.terrain == TerrainType::Badlands {
        return if y > 200 {
            Biome::ERODED_BADLANDS.id
        } else if moist > 0.35 && y > 130 {
            Biome::WOODED_BADLANDS.id
        } else {
            Biome::BADLANDS.id
        };
    }

    if col.terrain == TerrainType::Beach && y <= SEA_LEVEL + 6 {
        return if col.erosion <= -0.85 {
            Biome::STONY_SHORE.id
        } else if temp < 0.24 {
            Biome::SNOWY_BEACH.id
        } else {
            Biome::BEACH.id
        };
    }

    if matches!(col.terrain, TerrainType::Volcano | TerrainType::VolcanoPipe) && y >= 190 {
        return Biome::STONY_PEAKS.id;
    }

    if y >= 310 {
        return if temp < 0.38 {
            Biome::FROZEN_PEAKS.id
        } else if temp < 0.62 {
            Biome::JAGGED_PEAKS.id
        } else {
            Biome::STONY_PEAKS.id
        };
    }
    if y >= 235 {
        return if col.has_snow || temp < 0.35 {
            Biome::SNOWY_SLOPES.id
        } else if temp < 0.50 {
            Biome::GROVE.id
        } else if moist > 0.58 {
            Biome::CHERRY_GROVE.id
        } else {
            Biome::MEADOW.id
        };
    }

    let sub = fast_pos_hash(x >> 7, 13, z >> 7) & 3;
    match col.biome {
        BiomeType::TropicalRainforest => {
            if moist > 0.72 {
                Biome::JUNGLE.id
            } else if sub == 0 {
                Biome::BAMBOO_JUNGLE.id
            } else {
                Biome::SPARSE_JUNGLE.id
            }
        }
        BiomeType::Savanna => {
            if y > 135 {
                Biome::SAVANNA_PLATEAU.id
            } else {
                Biome::SAVANNA.id
            }
        }
        BiomeType::Desert => Biome::DESERT.id,
        BiomeType::TemperateRainforest => {
            if moist > 0.68 {
                Biome::DARK_FOREST.id
            } else {
                Biome::OLD_GROWTH_SPRUCE_TAIGA.id
            }
        }
        BiomeType::TemperateForest => match sub {
            0 => Biome::BIRCH_FOREST.id,
            1 if moist > 0.52 => Biome::FLOWER_FOREST.id,
            _ => Biome::FOREST.id,
        },
        BiomeType::Grassland => {
            if y > 140 {
                Biome::MEADOW.id
            } else if sub == 0 {
                Biome::SUNFLOWER_PLAINS.id
            } else {
                Biome::PLAINS.id
            }
        }
        BiomeType::Steppe => {
            if temp > 0.58 {
                Biome::SAVANNA.id
            } else {
                Biome::PLAINS.id
            }
        }
        BiomeType::ColdSteppe => {
            if y > 135 {
                Biome::WINDSWEPT_HILLS.id
            } else {
                Biome::TAIGA.id
            }
        }
        BiomeType::Taiga => {
            if temp < 0.24 {
                Biome::SNOWY_TAIGA.id
            } else if sub == 0 {
                Biome::OLD_GROWTH_PINE_TAIGA.id
            } else {
                Biome::TAIGA.id
            }
        }
        BiomeType::Tundra => Biome::SNOWY_PLAINS.id,
        BiomeType::Alpine => {
            if y > 190 {
                Biome::SNOWY_SLOPES.id
            } else {
                Biome::GROVE.id
            }
        }
    }
}

#[inline]
#[must_use]
pub const fn fast_pos_hash(x: i32, y: i32, z: i32) -> u32 {
    let h = (x as u32).wrapping_mul(374_761_393)
        ^ (y as u32).wrapping_mul(668_265_263)
        ^ (z as u32).wrapping_mul(2_147_483_647);
    let h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^ (h >> 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continental_macro_geography_invariants() {
        let terrain = ContinentalTerrain::new(12_345_678);
        let (sx, sy, sz) = terrain.find_spawn_position();
        assert!(
            sy > SEA_LEVEL && sy < 400,
            "spawn should sit on dry land above sea level, got ({sx}, {sy}, {sz})"
        );
        let spawn_col = terrain.sample_column(sx, sz);
        assert_eq!(spawn_col.surface_y + 1, sy);
    }
}
