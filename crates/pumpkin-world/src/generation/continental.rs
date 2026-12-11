//! Versioned `GuildmarkWorld` + `ReTerraForged` 0.0.36 Overworld terrain wrapper for `PunyPumpkin`.
//!
//! Delegates terrain, progression rings, 14 `RegionKind`s, deterministic landmark site flattening,
//! rivers, hydraulic erosion, and strata to the canonical Git-pinned `guildmark-world` +
//! `pumpkin-reterraforged` workspace — identical bit-for-bit to `PunyHorizon`'s 256–512+ chunk
//! Vulkan far-LOD generator.

use std::path::Path;
use std::sync::Arc;

use guildmark_world::{
    ContinentalLodHandshake, GuildmarkColumn, GuildmarkWorld, LandmarkSurface, NearbyLandmarks,
    RegionKind, RegionalFeatureHint, SilhouetteMaterial, WorldgenVersion,
};
use pumpkin_data::{Block, BlockStateId, chunk::Biome, structures::StructureKeys};
use pumpkin_reterraforged::RtfColumn;
use pumpkin_reterraforged::cell::{BiomeType, TerrainType};
use pumpkin_reterraforged::strata::{RockKind, SurfaceKind};
use pumpkin_util::math::position::BlockPos;
use serde::{Deserialize, Serialize};

/// Standard Overworld sea level.
pub const SEA_LEVEL: i32 = 63;
/// Deep underground lava lake level.
pub const DEEP_LAVA_LEVEL: i32 = -54;

/// Immutable per-Chronicle worldgen metadata stored in `<world>/guildmark/worldgen_snapshot.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldgenSnapshot {
    pub worldgen_version: u32,
    pub seed: i64,
    pub world_era: u8,
    pub built_wonders_mask: u64,
}

impl WorldgenSnapshot {
    #[must_use]
    pub const fn version(&self) -> WorldgenVersion {
        match WorldgenVersion::from_u32(self.worldgen_version) {
            Some(v) => v,
            None => WorldgenVersion::V1,
        }
    }

    /// Loads `<world>/guildmark/worldgen_snapshot.json`, or creates and persists one atomically.
    ///
    /// Legacy worlds that already contain chunk files in `region_folder` without a snapshot are
    /// automatically pinned to [`WorldgenVersion::V1`] so existing saves are never altered.
    #[must_use]
    pub fn load_or_create(root_folder: &Path, region_folder: &Path, seed: i64) -> Self {
        let gm_dir = root_folder.join("guildmark");
        let snap_path = gm_dir.join("worldgen_snapshot.json");

        let mut snap = if let Ok(raw) = std::fs::read_to_string(&snap_path)
            && let Ok(parsed) = serde_json::from_str::<Self>(&raw)
        {
            parsed
        } else {
            let has_existing_chunks = std::fs::read_dir(region_folder).is_ok_and(|mut it| {
                it.any(|entry| {
                    entry.is_ok_and(|e| {
                        let name = e.file_name();
                        let s = name.to_string_lossy();
                        s.ends_with(".pump") || s.ends_with(".mca")
                    })
                })
            });
            let pinned_version = if has_existing_chunks {
                WorldgenVersion::V1
            } else {
                WorldgenVersion::LATEST
            };
            let created = Self {
                worldgen_version: pinned_version.as_u32(),
                seed,
                world_era: 1,
                built_wonders_mask: 0,
            };
            if std::fs::create_dir_all(&gm_dir).is_ok()
                && let Ok(json) = serde_json::to_string_pretty(&created)
            {
                let tmp = gm_dir.join("worldgen_snapshot.json.tmp");
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &snap_path);
                }
            }
            created
        };

        // Optional dev/E2E override for previewing built Era V World-Wonders on the horizon.
        if let Ok(raw_mask) = std::env::var("GUILDMARK_WONDERS_MASK") {
            let trimmed = raw_mask.trim();
            let parsed = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .map_or_else(
                    || trimmed.parse::<u64>().ok(),
                    |hex| u64::from_str_radix(hex, 16).ok(),
                );
            if let Some(mask) = parsed {
                snap.built_wonders_mask = mask;
                if mask != 0 && snap.world_era < 5 {
                    snap.world_era = 5;
                }
            }
        }

        snap
    }
}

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
    /// Guildmark region, progression tier, and landmark surface metadata.
    pub gm: GuildmarkColumn,
}

impl ColumnSample {
    #[inline]
    #[must_use]
    fn from_gm(gm: GuildmarkColumn, x: i32, z: i32) -> Self {
        let rtf = gm.rtf;
        let is_ocean = rtf.terrain.is_ocean()
            || (rtf.surface_y < SEA_LEVEL && !rtf.terrain.is_river() && !rtf.terrain.is_lake());
        let is_river = rtf.terrain.is_river() || rtf.terrain.is_lake();
        let biome_id = choose_vanilla_biome(&rtf, gm.region.kind, x, z);
        Self {
            surface_y: rtf.surface_y,
            is_ocean,
            is_river,
            temperature: rtf.temperature,
            moisture: rtf.moisture,
            biome_id,
            rtf,
            gm,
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
    /// Optional 1–2 block vertical accent placed directly above `surface_y` (e.g. Wardfire shrine,
    /// marsh bog lantern/moss carpet stand-in).
    pub above_first: Option<BlockStateId>,
    pub above_second: Option<BlockStateId>,
}

/// Thread-safe (`Send + Sync`) versioned Guildmark + `ReTerraForged` Overworld terrain generator.
#[derive(Clone)]
pub struct ContinentalTerrain {
    seed: u64,
    world: Arc<GuildmarkWorld>,
}

impl std::fmt::Debug for ContinentalTerrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContinentalTerrain")
            .field("seed", &self.seed)
            .field("version", &self.world.version())
            .finish_non_exhaustive()
    }
}

impl ContinentalTerrain {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self::new_versioned(seed, WorldgenVersion::LATEST)
    }

    #[must_use]
    pub fn new_versioned(seed: u64, version: WorldgenVersion) -> Self {
        Self {
            seed,
            world: Arc::new(GuildmarkWorld::new(version, seed as i64)),
        }
    }

    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    #[must_use]
    pub fn worldgen_version(&self) -> WorldgenVersion {
        self.world.version()
    }

    #[must_use]
    pub fn world(&self) -> &GuildmarkWorld {
        &self.world
    }

    #[must_use]
    pub fn handshake(&self, world_era: u8, built_wonders_mask: u64) -> ContinentalLodHandshake {
        self.world.handshake(world_era, built_wonders_mask)
    }

    #[must_use]
    pub fn nearby_landmarks(&self, x: i32, z: i32) -> NearbyLandmarks {
        self.world.nearby_landmarks(x, z)
    }

    /// Samples full post-erosion, post-ring, post-landmark column at `(x, z)`.
    #[must_use]
    pub fn sample_column(&self, x: i32, z: i32) -> ColumnSample {
        let gm = self.world.sample_column(x, z);
        ColumnSample::from_gm(gm, x, z)
    }

    /// Returns the solid surface block Y at `(x, z)` for structure placement & height queries.
    #[must_use]
    pub fn surface_height(&self, x: i32, z: i32) -> i32 {
        self.world.sample_column(x, z).rtf.surface_y
    }

    /// Fills all 256 columns (`local_z * 16 + local_x`) of chunk `(chunk_x, chunk_z)` using
    /// a single tile cache lookup and chunk-level landmark prefilter.
    pub fn fill_chunk_columns(&self, chunk_x: i32, chunk_z: i32, out: &mut Vec<ColumnSample>) {
        let base_x = chunk_x << 4;
        let base_z = chunk_z << 4;
        let mut raw = Vec::with_capacity(256);
        self.world.fill_chunk_columns(chunk_x, chunk_z, &mut raw);
        out.clear();
        out.reserve(256);
        for lz in 0..16i32 {
            let wz = base_z + lz;
            for lx in 0..16i32 {
                let wx = base_x + lx;
                let gm = raw[(lz * 16 + lx) as usize];
                out.push(ColumnSample::from_gm(gm, wx, wz));
            }
        }
    }

    /// Evaluates fast dry 3D cave density (`< 0.0` carves air).
    #[inline]
    #[must_use]
    pub fn sample_cave_density(&self, x: i32, y: i32, z: i32, surface_y: i32) -> f32 {
        self.world.cave_density(x, y, z, surface_y)
    }

    /// Resolves underground region (`CAVERN`, `DEEP`, `CRYSTAL`) below `surface_y`.
    #[inline]
    #[must_use]
    pub fn underground_region(&self, x: i32, y: i32, z: i32, surface_y: i32) -> Option<RegionKind> {
        self.world.underground_region(x, y, z, surface_y)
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

    /// Resolves exact surface top/subsurface/underwater blocks, Guildmark landmark surfaces,
    /// and regional ground dressings (`RegionTerrain` Phase A palette, upgradable to custom
    /// `guildmark:*` persistent registry IDs in Phase C).
    #[expect(clippy::too_many_lines)]
    #[must_use]
    pub fn surface_blocks(&self, col: &ColumnSample, x: i32, z: i32) -> SurfaceBlocks {
        let dirt = Block::DIRT.default_state.id;
        let sand = Block::SAND.default_state.id;
        let sandstone = Block::SANDSTONE.default_state.id;
        let gravel = Block::GRAVEL.default_state.id;
        let clay = Block::CLAY.default_state.id;
        let stone = Block::STONE.default_state.id;

        // 1. Guildmark V2 deterministic landmark surfaces (plazas, roads, Wardfire shrines, plinths).
        if self.world.version() == WorldgenVersion::V2
            && let Some(lm_blocks) = landmark_surface_blocks(col, x, z)
        {
            return lm_blocks;
        }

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

        let mut base = match col.rtf.surface {
            SurfaceKind::Grass => SurfaceBlocks {
                top_id: Block::GRASS_BLOCK.default_state.id,
                under_id: dirt,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::Podzol => SurfaceBlocks {
                top_id: Block::PODZOL.default_state.id,
                under_id: dirt,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::Mycelium => SurfaceBlocks {
                top_id: Block::MYCELIUM.default_state.id,
                under_id: dirt,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::Sand => SurfaceBlocks {
                top_id: sand,
                under_id: sand,
                deep_id: sandstone,
                underwater_id: sand,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::RedSand => SurfaceBlocks {
                top_id: Block::RED_SAND.default_state.id,
                under_id: Block::RED_SAND.default_state.id,
                deep_id: Block::RED_SANDSTONE.default_state.id,
                underwater_id: Block::RED_SAND.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::Gravel => SurfaceBlocks {
                top_id: gravel,
                under_id: gravel,
                deep_id: stone,
                underwater_id: gravel,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::Clay => SurfaceBlocks {
                top_id: clay,
                under_id: clay,
                deep_id: dirt,
                underwater_id: clay,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::CoarseDirt => SurfaceBlocks {
                top_id: Block::COARSE_DIRT.default_state.id,
                under_id: Block::COARSE_DIRT.default_state.id,
                deep_id: stone,
                underwater_id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::SmoothSandstone => SurfaceBlocks {
                top_id: Block::SMOOTH_SANDSTONE.default_state.id,
                under_id: sandstone,
                deep_id: sandstone,
                underwater_id: sand,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::SmoothRedSandstone => SurfaceBlocks {
                top_id: Block::SMOOTH_RED_SANDSTONE.default_state.id,
                under_id: Block::RED_SANDSTONE.default_state.id,
                deep_id: Block::RED_SANDSTONE.default_state.id,
                underwater_id: Block::RED_SAND.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::SnowBlock => SurfaceBlocks {
                top_id: Block::SNOW_BLOCK.default_state.id,
                under_id: Block::SNOW_BLOCK.default_state.id,
                deep_id: stone,
                underwater_id: gravel,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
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
                    above_first: None,
                    above_second: None,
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
                above_first: None,
                above_second: None,
            },
            SurfaceKind::VolcanoBlackstone => SurfaceBlocks {
                top_id: Block::BLACKSTONE.default_state.id,
                under_id: Block::BLACKSTONE.default_state.id,
                deep_id: Block::BASALT.default_state.id,
                underwater_id: Block::BLACKSTONE.default_state.id,
                surface_depth: 5,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
            SurfaceKind::BadlandsTerracotta => SurfaceBlocks {
                top_id: Block::TERRACOTTA.default_state.id,
                under_id: Block::TERRACOTTA.default_state.id,
                deep_id: Block::TERRACOTTA.default_state.id,
                underwater_id: Block::RED_SAND.default_state.id,
                surface_depth: 12,
                use_strata_rock: true,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            },
        };

        // 2. Guildmark V2 regional ground dressing (MarshGrowth, Ashfall, Rime).
        if self.world.version() == WorldgenVersion::V2
            && !col.is_ocean
            && !col.is_river
            && col.surface_y >= SEA_LEVEL
            && let Some(kind) = col.gm.region.kind
        {
            apply_regional_ground_dressing(&mut base, kind.feature_hint(), col, x, z);
        }

        base
    }

    /// Validates whether a vanilla Overworld structure may start at `start_pos` using the REAL
    /// `ReTerraForged` / `Guildmark V2` continental biome, real surface height (preventing
    /// inland shipwrecks), and Guildmark landmark exclusion zones (preventing vanilla villages
    /// from stomping on Capitals, Villages, Wardfires, or Wonders).
    #[must_use]
    pub fn allows_vanilla_structure(
        &self,
        key: StructureKeys,
        start_pos: BlockPos,
        allowed_biomes: &[u16],
    ) -> bool {
        let x = start_pos.0.x;
        let z = start_pos.0.z;
        let col = self.sample_column(x, z);

        // 1. Validate against the REAL continental biome (never vanilla Mojang multi-noise!).
        if !allowed_biomes.contains(&u16::from(col.biome_id)) {
            return false;
        }

        // 2. Enforce real terrain elevation for ocean & coastal structures.
        match key {
            StructureKeys::Shipwreck
            | StructureKeys::OceanRuinCold
            | StructureKeys::OceanRuinWarm
            | StructureKeys::Monument
                if !col.is_ocean || col.surface_y >= SEA_LEVEL - 2 =>
            {
                return false;
            }
            StructureKeys::ShipwreckBeached | StructureKeys::BuriedTreasure
                if col.surface_y > SEA_LEVEL + 3
                    || (!col.is_ocean && !col.rtf.terrain.is_coast()) =>
            {
                return false;
            }
            _ => {}
        }

        // 3. Keep vanilla surface structures cleanly outside Guildmark V2 landmark pads.
        let is_underground = matches!(
            key,
            StructureKeys::Mineshaft
                | StructureKeys::MineshaftMesa
                | StructureKeys::Stronghold
                | StructureKeys::AncientCity
                | StructureKeys::TrialChambers
        );
        is_underground || !self.world.is_in_structure_exclusion(x, z)
    }

    /// Finds a scenic, safe inland spawn position `(x, surface_y + 1, z)`.
    #[must_use]
    pub fn find_spawn_position(&self) -> (i32, i32, i32) {
        self.world.find_spawn_position()
    }
}

/// Maps a [`SilhouetteMaterial`] from `guildmark-world` into weathered playable Minecraft blocks
/// for real starter Capital curtain walls, corner bastions, Citadel Keep, and Village wells.
#[inline]
#[must_use]
pub fn silhouette_material_to_state(
    mat: SilhouetteMaterial,
    x: i32,
    y: i32,
    z: i32,
) -> BlockStateId {
    let h = fast_pos_hash(x, y, z);
    match mat {
        SilhouetteMaterial::StoneWall => match h & 7 {
            0 => Block::MOSSY_STONE_BRICKS.default_state.id,
            1 => Block::CRACKED_STONE_BRICKS.default_state.id,
            _ => Block::STONE_BRICKS.default_state.id,
        },
        SilhouetteMaterial::DarkRoof => match h & 3 {
            0 => Block::CRACKED_DEEPSLATE_TILES.default_state.id,
            _ => Block::DEEPSLATE_TILES.default_state.id,
        },
        SilhouetteMaterial::KeepStone => match h & 7 {
            0 | 1 => Block::POLISHED_ANDESITE.default_state.id,
            2 => Block::CHISELED_STONE_BRICKS.default_state.id,
            _ => Block::STONE_BRICKS.default_state.id,
        },
        SilhouetteMaterial::GoldBeacon => Block::GLOWSTONE.default_state.id,
        SilhouetteMaterial::TimberHall => Block::SPRUCE_LOG.default_state.id,
        SilhouetteMaterial::HarbourStone => match h & 3 {
            0 => Block::POLISHED_ANDESITE.default_state.id,
            _ => Block::STONE_BRICKS.default_state.id,
        },
        SilhouetteMaterial::WonderMarble => match h & 3 {
            0 => Block::CALCITE.default_state.id,
            _ => Block::QUARTZ_BRICKS.default_state.id,
        },
        SilhouetteMaterial::WonderGold => Block::GOLD_BLOCK.default_state.id,
    }
}

#[expect(clippy::too_many_lines)]
fn landmark_surface_blocks(col: &ColumnSample, x: i32, z: i32) -> Option<SurfaceBlocks> {
    let stone = Block::STONE.default_state.id;
    let dirt = Block::DIRT.default_state.id;
    let h = fast_pos_hash(x, 17, z);

    match col.gm.landmark {
        LandmarkSurface::None | LandmarkSurface::CapitalTerrace | LandmarkSurface::VillageGreen => {
            None
        }
        LandmarkSurface::CapitalKeepPlinth => {
            let top = if (x + z).trailing_zeros() >= 2 {
                Block::CHISELED_STONE_BRICKS.default_state.id
            } else if h.trailing_zeros() >= 3 {
                Block::MOSSY_STONE_BRICKS.default_state.id
            } else {
                Block::STONE_BRICKS.default_state.id
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: Block::STONE_BRICKS.default_state.id,
                deep_id: stone,
                underwater_id: Block::COBBLESTONE.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            })
        }
        LandmarkSurface::CapitalPlaza => {
            let top = match h & 7 {
                0 => Block::CRACKED_STONE_BRICKS.default_state.id,
                1 | 2 => Block::POLISHED_ANDESITE.default_state.id,
                _ => Block::STONE_BRICKS.default_state.id,
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: Block::COBBLESTONE.default_state.id,
                deep_id: stone,
                underwater_id: Block::COBBLESTONE.default_state.id,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            })
        }
        LandmarkSurface::CapitalWallFootprint => {
            let top = if h.trailing_zeros() >= 2 {
                Block::MOSSY_STONE_BRICKS.default_state.id
            } else {
                Block::DEEPSLATE_BRICKS.default_state.id
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: Block::COBBLED_DEEPSLATE.default_state.id,
                deep_id: stone,
                underwater_id: Block::COBBLED_DEEPSLATE.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            })
        }
        LandmarkSurface::CapitalHarbourQuay => {
            let top = match h & 7 {
                0 => Block::MOSSY_STONE_BRICKS.default_state.id,
                1 | 2 => Block::POLISHED_ANDESITE.default_state.id,
                _ => Block::STONE_BRICKS.default_state.id,
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: Block::COBBLESTONE.default_state.id,
                deep_id: stone,
                underwater_id: Block::COBBLESTONE.default_state.id,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            })
        }
        LandmarkSurface::RoadSurface => {
            let top = match h % 10 {
                0 | 1 => Block::COBBLESTONE.default_state.id,
                2 | 3 => Block::GRAVEL.default_state.id,
                4 | 5 => Block::COARSE_DIRT.default_state.id,
                _ => Block::DIRT_PATH.default_state.id,
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: dirt,
                deep_id: stone,
                underwater_id: Block::COBBLESTONE.default_state.id,
                surface_depth: 3,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            })
        }
        LandmarkSurface::WardfireDais { center_x, center_z } => {
            let dx = (x - center_x).abs();
            let dz = (z - center_z).abs();
            let top = if dx <= 1 && dz <= 1 {
                Block::GILDED_BLACKSTONE.default_state.id
            } else if dx + dz <= 4 {
                Block::POLISHED_DEEPSLATE.default_state.id
            } else {
                Block::STONE_BRICKS.default_state.id
            };
            let (above_first, above_second) = if dx == 0 && dz == 0 {
                (
                    Some(Block::CHISELED_DEEPSLATE.default_state.id),
                    Some(Block::SOUL_CAMPFIRE.default_state.id),
                )
            } else if dx == 3 && dz == 3 {
                (
                    Some(Block::DEEPSLATE_BRICK_WALL.default_state.id),
                    Some(Block::LANTERN.default_state.id),
                )
            } else {
                (None, None)
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: Block::COBBLED_DEEPSLATE.default_state.id,
                deep_id: stone,
                underwater_id: Block::COBBLED_DEEPSLATE.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first,
                above_second,
            })
        }
        LandmarkSurface::WonderPlinth { .. } => {
            let top = if (x + z).trailing_zeros() >= 2 {
                Block::QUARTZ_BRICKS.default_state.id
            } else {
                Block::CALCITE.default_state.id
            };
            Some(SurfaceBlocks {
                top_id: top,
                under_id: Block::SMOOTH_QUARTZ.default_state.id,
                deep_id: stone,
                underwater_id: Block::CALCITE.default_state.id,
                surface_depth: 4,
                use_strata_rock: false,
                place_snow_layer: false,
                above_first: None,
                above_second: None,
            })
        }
    }
}

fn apply_regional_ground_dressing(
    base: &mut SurfaceBlocks,
    hint: RegionalFeatureHint,
    col: &ColumnSample,
    x: i32,
    z: i32,
) {
    let h = fast_pos_hash(x, 31, z);
    match hint {
        RegionalFeatureHint::MarshGrowth => {
            if col.surface_y <= SEA_LEVEL + 6 {
                if h.trailing_zeros() >= 2 {
                    base.top_id = Block::MUD.default_state.id;
                    base.under_id = Block::MUD.default_state.id;
                } else if (h & 31) == 1 {
                    // Stand-in for guildmark:bog_rot carpet
                    base.above_first = Some(Block::MOSS_CARPET.default_state.id);
                } else if (h & 255) == 7 {
                    // Stand-in for glowing guildmark:bog_lantern
                    base.above_first = Some(Block::OCHRE_FROGLIGHT.default_state.id);
                }
            }
        }
        RegionalFeatureHint::Ashfall => {
            if h.trailing_zeros() >= 3 {
                base.top_id = Block::TUFF.default_state.id;
            } else if (h & 63) == 3 && col.surface_y > SEA_LEVEL + 16 {
                // Stand-in for guildmark:ember_vent
                base.top_id = Block::MAGMA_BLOCK.default_state.id;
            }
        }
        RegionalFeatureHint::Rime => {
            if col.rtf.gradient > 0.45 && col.surface_y > 160 && h.trailing_zeros() >= 3 {
                // Stand-in for guildmark:hoarfrost / frozen rime ribs
                base.top_id = Block::PACKED_ICE.default_state.id;
            }
        }
        RegionalFeatureHint::None | RegionalFeatureHint::CrystalGrowth => {}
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
fn choose_vanilla_biome(col: &RtfColumn, region: Option<RegionKind>, x: i32, z: i32) -> u8 {
    if region == Some(RegionKind::Mushroom) {
        return Biome::MUSHROOM_FIELDS.id;
    }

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

/// Cached process-level `GUILDMARK_WONDERS_MASK` preview mask used to align Era V World-Wonder
/// chunk masonry with the `continental_lod` v3 handshake.
#[must_use]
pub fn env_wonders_mask() -> u64 {
    static MASK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        std::env::var("GUILDMARK_WONDERS_MASK")
            .ok()
            .and_then(|raw| {
                let t = raw.trim();
                t.strip_prefix("0x")
                    .or_else(|| t.strip_prefix("0X"))
                    .map_or_else(|| t.parse::<u64>().ok(), |hex| u64::from_str_radix(hex, 16).ok())
            })
            .unwrap_or(0)
    })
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

    #[test]
    fn structure_validation_rejects_inland_shipwrecks_and_capital_villages() {
        let terrain = ContinentalTerrain::new(12_345_678);
        let (sx, sy, sz) = terrain.find_spawn_position();
        let ocean_biomes = [u16::from(Biome::OCEAN.id), u16::from(Biome::DEEP_OCEAN.id)];
        assert!(
            !terrain.allows_vanilla_structure(
                StructureKeys::Shipwreck,
                BlockPos::new(sx, sy, sz),
                &ocean_biomes,
            ),
            "shipwreck must never spawn on dry inland terrain"
        );

        let snowy_biomes = [u16::from(Biome::SNOWY_PLAINS.id)];
        assert!(
            !terrain.allows_vanilla_structure(
                StructureKeys::VillageSnowy,
                BlockPos::new(sx, sy, sz),
                &snowy_biomes,
            ),
            "snowy village must never spawn in warm Heartland spawn"
        );

        if let Some(cap) = terrain.nearby_landmarks(sx, sz).nearest_capital {
            let cap_col = terrain.sample_column(cap.x, cap.z);
            let matching_biome = [u16::from(cap_col.biome_id)];
            assert!(
                !terrain.allows_vanilla_structure(
                    StructureKeys::VillagePlains,
                    BlockPos::new(cap.x, cap.base_y, cap.z),
                    &matching_biome,
                ),
                "vanilla village must never overlap a Guildmark Capital footprint"
            );
        }
    }

    #[test]
    fn v1_worldgen_stays_bit_for_bit_frozen() {
        let terrain = ContinentalTerrain::new_versioned(12_345_678, WorldgenVersion::V1);
        assert_eq!(terrain.sample_column(-48, -48).surface_y, 82);
    }
}
