use crate::generation::structure::placement::GlobalStructureCache;
use std::cell::RefCell;
use std::sync::{Arc, LazyLock, Mutex};

const MAX_POOLED_BLOCK_MAPS: usize = 8;

thread_local! {
    static FLAT_BLOCK_MAP_POOL: RefCell<Vec<Vec<BlockStateId>>> = const { RefCell::new(Vec::new()) };
}

fn acquire_flat_block_map() -> Vec<BlockStateId> {
    FLAT_BLOCK_MAP_POOL.with(|pool| pool.borrow_mut().pop().unwrap_or_default())
}

/// Wrapper around `Vec<BlockStateId>` that returns allocated buffers to a
/// thread-local pool on drop without requiring `ProtoChunk` itself to implement `Drop`.
#[derive(Default)]
pub(crate) struct PooledFlatBlockMap(Vec<BlockStateId>);

impl PooledFlatBlockMap {
    const fn new() -> Self {
        Self(Vec::new())
    }
}

impl std::ops::Deref for PooledFlatBlockMap {
    type Target = Vec<BlockStateId>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for PooledFlatBlockMap {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for PooledFlatBlockMap {
    fn drop(&mut self) {
        let mut map = std::mem::take(&mut self.0);
        if map.capacity() >= BlockPalette::VOLUME {
            map.clear();
            FLAT_BLOCK_MAP_POOL.with(|pool| {
                let mut pool = pool.borrow_mut();
                if pool.len() < MAX_POOLED_BLOCK_MAPS {
                    pool.push(map);
                }
            });
        }
    }
}

use pumpkin_data::block_properties::is_air;
use pumpkin_data::chunk::DoublePerlinNoiseParameters;
use pumpkin_data::fluid::{Fluid, FluidState};
use pumpkin_data::structures::{
    Structure, StructureKeys, StructurePlacementType, StructureSet, WeightedEntry,
};
use pumpkin_data::tag::RegistryKey;
use pumpkin_data::{Block, BlockState, block_properties::blocks_movement, chunk::Biome};
use pumpkin_data::{BlockId, BlockStateId, tag};
use pumpkin_util::random::xoroshiro128::XoroshiroSplitter;
use pumpkin_util::random::{RandomImpl, get_large_feature_seed, legacy_rand::LegacyRand};
use pumpkin_util::{
    HeightMap,
    math::{block_box::BlockBox, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, get_decorator_seed, worldgen_random::WorldgenRandom},
};
use rustc_hash::FxHashMap;

use super::{
    GlobalRandomConfig, biome_coords,
    blender::{Blender, BlenderImpl},
    feature::placed_features::PLACED_FEATURES,
    feature_order::for_each_selected_feature,
    noise::router::{
        multi_noise_sampler::MultiNoiseSampler, proto_noise_router::DoublePerlinNoiseBuilder,
        surface_height_sampler::SurfaceHeightEstimateSampler,
    },
    positions::chunk_pos::{start_block_x, start_block_z},
    section_coords,
    surface::{
        MaterialRuleContext, VeinContext, collect_prebaked_surface_samplers,
        estimate_surface_height, terrain::SurfaceTerrainBuilder, test_vertical_gradient_resolved,
    },
};
use crate::biome::BiomeSupplier;
use crate::chunk::format::LightContainer;
use crate::chunk::palette::BlockPalette;
use crate::chunk::{ChunkData, ChunkHeightmapType, ChunkLight};
use crate::chunk_system::{StagedChunkEnum, generation_cache::SurfaceBiomeNeighborhood};
use crate::generation::height_limit::HeightLimitView;
use crate::generation::noise::aquifer_sampler::{FluidLevel, FluidLevelSamplerImpl};
use crate::generation::noise::perlin::DoublePerlinNoiseSampler;
use crate::generation::noise::router::{
    chunk_noise_router::ChunkVeinRouter,
    density_volume::{DensityBuffer, DensityVolume},
    surface_height_sampler::SurfaceHeightSamplerBuilderOptions,
};
use crate::generation::noise::{CHUNK_DIM, ChunkNoiseGenerator};
use crate::generation::section_coords::section_to_block;
use crate::generation::structure::lazily_generate_structure;
use crate::generation::structure::placement::should_generate_structure;
use crate::generation::structure::structures::{
    StructureGeneratorContext, StructureInstance, StructurePiecesCollector, create_chunk_random,
};
use crate::generation::surface::rule::CompiledSurfaceRule;
use crate::{
    chunk::CHUNK_AREA,
    generation::{biome, positions::chunk_pos},
    world::{BlockAccessor, WorldPortalExt},
};
use pumpkin_data::tag::get_tag_ids;
use pumpkin_nbt::compound::NbtCompound;

use crate::generation::structure::template::BlockPlacer;
use crate::tick::{ScheduledTick, TickPriority};

pub trait GenerationCache: HeightLimitView + BlockAccessor {
    fn get_center_chunk_mut(&mut self) -> &mut ProtoChunk;
    fn get_center_chunk(&self) -> &ProtoChunk;

    fn get_chunk_mut(&mut self, chunk_x: i32, chunk_z: i32) -> Option<&mut ProtoChunk>;
    fn get_chunk(&self, chunk_x: i32, chunk_z: i32) -> Option<&ProtoChunk>;

    fn try_get_proto_chunk(&self, chunk_x: i32, chunk_z: i32) -> Option<&ProtoChunk>;

    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId;
    fn get_fluid_and_fluid_state(&self, position: &Vector3<i32>) -> (&'static Fluid, FluidState);
    fn get_sky_light_level(&self, pos: &BlockPos) -> u8;
    fn get_block_light_level(&self, pos: &BlockPos) -> u8;
    fn set_block_state(&mut self, pos: &Vector3<i32>, block_state: &BlockState);
    fn add_block_entity(&mut self, pos: &Vector3<i32>, nbt: NbtCompound);
    fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32;
    fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn top_block_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.get_top_y(&HeightMap::WorldSurfaceWg, x, z)
    }
    fn ocean_floor_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.get_top_y(&HeightMap::OceanFloorWg, x, z)
    }
    fn is_air(&self, local_pos: &Vector3<i32>) -> bool;
    fn get_biome_for_terrain_gen(&self, x: i32, y: i32, z: i32) -> &'static Biome;
    fn get_blending_data(
        &self,
        chunk_x: i32,
        chunk_z: i32,
    ) -> Option<&crate::generation::blender::blending_data::BlendingData>;
    fn get_sea_level(&self) -> i32 {
        self.get_center_chunk().get_sea_level()
    }
}

const AIR_BLOCK: Block = Block::AIR;

pub struct StandardChunkFluidLevelSampler {
    top_fluid: FluidLevel,
    bottom_fluid: FluidLevel,
    bottom_y: i32,
}

impl StandardChunkFluidLevelSampler {
    #[must_use]
    pub fn new(top_fluid: FluidLevel, bottom_fluid: FluidLevel) -> Self {
        let bottom_y = top_fluid
            .max_y_exclusive()
            .min(bottom_fluid.max_y_exclusive());
        Self {
            top_fluid,
            bottom_fluid,
            bottom_y,
        }
    }
}

impl FluidLevelSamplerImpl for StandardChunkFluidLevelSampler {
    fn get_fluid_level(&self, _x: i32, y: i32, _z: i32) -> &FluidLevel {
        if y < self.bottom_y {
            &self.bottom_fluid
        } else {
            &self.top_fluid
        }
    }
}

pub struct ProtoChunk {
    pub x: i32,
    pub z: i32,
    pub default_block: &'static BlockState,
    biome_mixer_seed: i64,
    pub(crate) flat_block_map: PooledFlatBlockMap,
    /// Conservative bitmask of sections (`0..63`, plus bit 63 as overflow sentinel for `>= 63`)
    /// that have had at least one light-emitting block written during worldgen.
    pub(crate) emissive_sections_mask: u64,
    pub flat_biome_map: Box<[u8]>,
    pub flat_surface_height_map: [i16; CHUNK_AREA],
    pub flat_ocean_floor_height_map: [i16; CHUNK_AREA],
    pub flat_surface_wg_height_map: [i16; CHUNK_AREA],
    pub flat_ocean_floor_wg_height_map: [i16; CHUNK_AREA],
    pub flat_motion_blocking_height_map: [i16; CHUNK_AREA],
    pub flat_motion_blocking_no_leaves_height_map: [i16; CHUNK_AREA],
    pub(crate) structure_starts: FxHashMap<StructureKeys, StructureInstance>,
    pub(crate) structure_references: Vec<(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)>,

    height: u16,
    bottom_y: i8,
    generation_height: u16,
    generation_bottom_y: i8,
    sea_level: i32,
    pub stage: StagedChunkEnum,
    pub light: ChunkLight,
    pub blending_data: Option<crate::generation::blender::blending_data::BlendingData>,
    pub pending_block_entities: Vec<NbtCompound>,
    pending_structure_entities: Vec<NbtCompound>,
    pub fluid_ticks: Vec<ScheduledTick<&'static Fluid>>,
    pub(crate) surface_height_cache: FxHashMap<u64, i32>,
    pub(crate) aquifer_sampler:
        Option<Box<crate::generation::noise::aquifer_sampler::WorldAquiferSampler>>,
}

pub struct TerrainCache {
    pub terrain_builder: SurfaceTerrainBuilder,
    pub surface_noise: DoublePerlinNoiseSampler,
    pub secondary_noise: DoublePerlinNoiseSampler,
    pub noise_threshold_samplers: Vec<(usize, DoublePerlinNoiseSampler)>,
    pub vertical_gradient_splitters: Vec<((u64, u64), XoroshiroSplitter)>,
    pub legacy_root_seed: i64,
}

impl TerrainCache {
    #[must_use]
    pub fn from_random(random_config: &GlobalRandomConfig) -> Self {
        Self::from_random_and_rule(random_config, &pumpkin_data::material_rule::OVERWORLD)
    }

    #[must_use]
    pub fn from_random_and_rule(
        random_config: &GlobalRandomConfig,
        surface_rule: &'static pumpkin_data::material_rule::MaterialRule,
    ) -> Self {
        let random = &random_config.base_random_deriver;
        let terrain_builder = SurfaceTerrainBuilder::new(random);
        let surface_noise = DoublePerlinNoiseBuilder::get_noise_sampler(
            &random_config.base_random_deriver,
            random_config.legacy_random_source,
            random_config.seed,
            &DoublePerlinNoiseParameters::SURFACE,
        );
        let secondary_noise = DoublePerlinNoiseBuilder::get_noise_sampler(
            &random_config.base_random_deriver,
            random_config.legacy_random_source,
            random_config.seed,
            &DoublePerlinNoiseParameters::SURFACE_SECONDARY,
        );
        let mut noise_threshold_samplers = Vec::new();
        let mut vertical_gradient_splitters = Vec::new();
        collect_prebaked_surface_samplers(
            surface_rule,
            random,
            random_config.legacy_random_source,
            random_config.seed,
            &mut noise_threshold_samplers,
            &mut vertical_gradient_splitters,
        );
        let legacy_root_seed = {
            let mut root = LegacyRand::from_seed(random_config.seed);
            root.next_i64()
        };
        Self {
            terrain_builder,
            surface_noise,
            secondary_noise,
            noise_threshold_samplers,
            vertical_gradient_splitters,
            legacy_root_seed,
        }
    }
}

impl ProtoChunk {
    #[must_use]
    pub const fn get_sea_level(&self) -> i32 {
        self.sea_level
    }

    #[cfg(test)]
    pub(crate) fn has_structure(&self, key: StructureKeys) -> bool {
        self.structure_starts.contains_key(&key)
            || self.structure_references.iter().any(|(k, _)| *k == key)
    }

    #[must_use]
    pub fn new(x: i32, z: i32, generator: &super::generator::WorldGenerator) -> Self {
        let dimension = generator.dimension();
        let height = dimension.height as u16;
        let bottom_y = dimension.min_y as i8;
        let section_count = (height as usize) / 16;

        let (generation_height, generation_bottom_y, sea_level) = match generator {
            super::generator::WorldGenerator::Noise(noise_gen) => {
                if noise_gen.continental.is_some() {
                    (height, bottom_y, noise_gen.settings.sea_level)
                } else {
                    let shape = noise_gen
                        .settings
                        .shape
                        .trim_height(bottom_y, (dimension.min_y + dimension.height) as u16);
                    (shape.height, shape.min_y, noise_gen.settings.sea_level)
                }
            }
            super::generator::WorldGenerator::Flat(_)
            | super::generator::WorldGenerator::Custom(_) => (height, bottom_y, 63),
        };

        let default_block = match generator {
            super::generator::WorldGenerator::Noise(noise_gen) => noise_gen.default_block,
            super::generator::WorldGenerator::Flat(_) => Block::AIR.default_state,
            super::generator::WorldGenerator::Custom(custom_gen) => custom_gen.default_block(),
        };
        let biome_mixer_seed = match generator {
            super::generator::WorldGenerator::Noise(noise_gen) => noise_gen.biome_mixer_seed,
            super::generator::WorldGenerator::Flat(flat_gen) => {
                crate::biome::hash_seed(flat_gen.seed)
            }
            super::generator::WorldGenerator::Custom(custom_gen) => custom_gen.biome_mixer_seed(),
        };

        let default_heightmap = [(bottom_y as i16) - 1; CHUNK_AREA];
        let unprimed_wg_heightmap = [i16::MIN; CHUNK_AREA];
        Self {
            x,
            z,
            default_block,
            biome_mixer_seed,
            flat_block_map: PooledFlatBlockMap::new(),
            emissive_sections_mask: 0,
            flat_biome_map: vec![
                Biome::PLAINS.id;
                biome_coords::from_block(CHUNK_DIM as i32) as usize
                    * biome_coords::from_block(CHUNK_DIM as i32) as usize
                    * biome_coords::from_block(height as i32) as usize
            ]
            .into_boxed_slice(),
            flat_surface_height_map: default_heightmap,
            flat_ocean_floor_height_map: default_heightmap,
            flat_surface_wg_height_map: unprimed_wg_heightmap,
            flat_ocean_floor_wg_height_map: unprimed_wg_heightmap,
            flat_motion_blocking_height_map: default_heightmap,
            flat_motion_blocking_no_leaves_height_map: default_heightmap,
            structure_starts: FxHashMap::default(),
            structure_references: Vec::new(),
            height,
            bottom_y,
            generation_height,
            generation_bottom_y,
            sea_level,
            stage: StagedChunkEnum::Empty,
            light: ChunkLight {
                sky_light: (0..section_count)
                    .map(|_| LightContainer::new_empty(0))
                    .collect(),
                block_light: (0..section_count)
                    .map(|_| LightContainer::new_empty(0))
                    .collect(),
            },
            blending_data: None,
            pending_block_entities: Vec::new(),
            pending_structure_entities: Vec::new(),
            fluid_ticks: Vec::new(),
            surface_height_cache: FxHashMap::default(),
            aquifer_sampler: None,
        }
    }

    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn from_chunk_data(
        chunk_data: &ChunkData,
        generator: &super::generator::WorldGenerator,
    ) -> Self {
        let mut proto_chunk = Self::new(chunk_data.x, chunk_data.z, generator);

        proto_chunk.light = chunk_data
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        proto_chunk
            .blending_data
            .clone_from(&chunk_data.blending_data);

        // Chunks loaded from disk carry their block entities in the chunk data.
        // Keep them so the world can create the block entities when the chunk
        // becomes active, and so saving the chunk again does not drop them.
        proto_chunk.pending_block_entities = chunk_data
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();

        let section_data = &chunk_data.section;
        let heightmap_data = chunk_data
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let block_sections_guard = section_data
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let biome_sections_guard = section_data
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let height = i32::from(proto_chunk.height());
        let y_offset = section_data.min_y - i32::from(proto_chunk.bottom_y());
        for (section_idx, block_palette) in block_sections_guard.iter().enumerate() {
            let section_base_y = section_idx as i32 * 16;

            if section_base_y >= height {
                continue;
            }

            // A new proto chunk is all air, so only other blocks need copying. The heightmaps
            // are restored below instead of being updated block by block.
            if !matches!(block_palette, BlockPalette::Homogeneous(id) if *id == BlockStateId::AIR) {
                for x in 0..16 {
                    for y in 0..16 {
                        let local_y = section_base_y + y as i32 + y_offset;
                        if !(0..height).contains(&local_y) {
                            continue;
                        }
                        for z in 0..16 {
                            let block_state_id = block_palette.get(x, y, z);
                            if block_state_id != BlockStateId::AIR {
                                let index =
                                    Self::local_pos_to_block_index(x as i32, local_y, z as i32);
                                if index >= proto_chunk.flat_block_map.len() {
                                    proto_chunk.reserve_block_section(local_y);
                                }
                                proto_chunk.flat_block_map[index] = block_state_id;
                                if crate::lighting::props::luminance(block_state_id) != 0 {
                                    proto_chunk.mark_emissive_section((local_y as usize) >> 4);
                                }
                            }
                        }
                    }
                }
            }

            if let Some(biome_palette) = biome_sections_guard.get(section_idx) {
                for x in 0..4 {
                    for y in 0..4 {
                        for z in 0..4 {
                            let biome_id = biome_palette.get(x, y, z);
                            let biome_y_idx = (section_idx * 4) + y;
                            let index = proto_chunk.local_biome_pos_to_biome_index(
                                x as i32,
                                biome_y_idx as i32,
                                z as i32,
                            );
                            proto_chunk.flat_biome_map[index] = biome_id;
                        }
                    }
                }
            }
        }
        drop(block_sections_guard);
        drop(biome_sections_guard);

        let populated_height = (proto_chunk.flat_block_map.len() / CHUNK_AREA) as i32;
        let bottom_y = i32::from(proto_chunk.bottom_y());
        for z in 0..16 {
            for x in 0..16 {
                let index = Self::local_position_to_height_map_index(x, z);

                proto_chunk.flat_motion_blocking_height_map[index] = heightmap_data.get(
                    ChunkHeightmapType::MotionBlocking,
                    x,
                    z,
                    section_data.min_y,
                ) as i16;

                proto_chunk.flat_motion_blocking_no_leaves_height_map[index] = heightmap_data.get(
                    ChunkHeightmapType::MotionBlockingNoLeaves,
                    x,
                    z,
                    section_data.min_y,
                )
                    as i16;

                let surface_height =
                    heightmap_data.get(ChunkHeightmapType::WorldSurface, x, z, section_data.min_y)
                        as i16;
                proto_chunk.flat_surface_height_map[index] = surface_height;
                proto_chunk.flat_surface_wg_height_map[index] = surface_height;

                // The ocean floor heightmap is not saved, so take the highest block that
                // blocks movement.
                let ocean_floor = (0..populated_height).rev().find(|&local_y| {
                    let state_id =
                        proto_chunk.flat_block_map[Self::local_pos_to_block_index(x, local_y, z)];
                    if state_id == BlockStateId::AIR {
                        return false;
                    }
                    let state = state_id.to_state();
                    !state.is_air() && blocks_movement(state, BlockId::from_state_id(state_id))
                });
                if let Some(local_y) = ocean_floor {
                    proto_chunk.flat_ocean_floor_height_map[index] = (bottom_y + local_y) as i16;
                }
                proto_chunk.flat_ocean_floor_wg_height_map[index] =
                    proto_chunk.flat_ocean_floor_height_map[index];
            }
        }

        let saved_stage = StagedChunkEnum::from(chunk_data.status);
        proto_chunk.stage = saved_stage;
        if let super::generator::WorldGenerator::Noise(generator) = generator
            && (StagedChunkEnum::StructureStart..StagedChunkEnum::Features).contains(&saved_stage)
        {
            // Structure starts and references are currently transient proto-chunk data.
            // Rebuild them when resuming a partially generated chunk so structures that
            // cross chunk boundaries are not truncated at the unload boundary.
            proto_chunk.stage = StagedChunkEnum::Biomes;
            proto_chunk.set_structure_starts(generator);
            if saved_stage >= StagedChunkEnum::StructureReferences {
                proto_chunk.set_structure_references(generator);
            }
            proto_chunk.stage = saved_stage;
        }
        proto_chunk
    }

    #[inline]
    #[must_use]
    pub const fn stage_id(&self) -> u8 {
        self.stage as u8
    }

    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    #[must_use]
    pub const fn bottom_y(&self) -> i8 {
        self.bottom_y
    }

    #[must_use]
    pub const fn generation_height(&self) -> u16 {
        self.generation_height
    }

    #[must_use]
    pub const fn generation_bottom_y(&self) -> i8 {
        self.generation_bottom_y
    }

    pub fn add_block_entity(&mut self, nbt: NbtCompound) {
        self.pending_block_entities.push(nbt);
    }

    pub fn take_pending_block_entities(&mut self) -> Vec<NbtCompound> {
        std::mem::take(&mut self.pending_block_entities)
    }

    pub fn add_structure_entity(&mut self, nbt: NbtCompound) {
        self.pending_structure_entities.push(nbt);
    }

    pub fn take_pending_structure_entities(&mut self) -> Vec<NbtCompound> {
        std::mem::take(&mut self.pending_structure_entities)
    }

    pub fn schedule_fluid_tick(&mut self, x: i32, y: i32, z: i32, fluid: &'static Fluid) {
        self.fluid_ticks.push(ScheduledTick {
            delay: 0,
            priority: TickPriority::Normal,
            position: BlockPos::new(x, y, z),
            value: fluid,
        });
    }

    fn update_height_map_column(
        &mut self,
        hm_index: usize,
        local_x: i32,
        local_y: i32,
        local_z: i32,
        y: i16,
        block_state: &BlockState,
    ) {
        if y < self.flat_ocean_floor_height_map[hm_index]
            .min(self.flat_motion_blocking_no_leaves_height_map[hm_index])
        {
            return;
        }
        let is_not_air = !block_state.is_air();
        let (is_ocean_floor, is_liquid, is_leaves) = if is_not_air {
            let block = BlockId::from_state_id(block_state.id);
            (
                blocks_movement(block_state, block),
                block_state.is_liquid(),
                block.has_tag(tag::Block::MINECRAFT_LEAVES),
            )
        } else {
            (false, false, false)
        };
        let motion_blocking = is_ocean_floor || is_liquid;
        let motion_blocking_no_leaves = motion_blocking && !is_leaves;

        if is_not_air && y > self.flat_surface_height_map[hm_index] {
            self.flat_surface_height_map[hm_index] = y;
        }
        if is_ocean_floor && y > self.flat_ocean_floor_height_map[hm_index] {
            self.flat_ocean_floor_height_map[hm_index] = y;
        }
        if motion_blocking && y > self.flat_motion_blocking_height_map[hm_index] {
            self.flat_motion_blocking_height_map[hm_index] = y;
        }
        if motion_blocking_no_leaves && y > self.flat_motion_blocking_no_leaves_height_map[hm_index]
        {
            self.flat_motion_blocking_no_leaves_height_map[hm_index] = y;
        }

        let mut lower_surface = !is_not_air && y == self.flat_surface_height_map[hm_index];
        let mut lower_ocean = !is_ocean_floor && y == self.flat_ocean_floor_height_map[hm_index];
        let mut lower_mb = !motion_blocking && y == self.flat_motion_blocking_height_map[hm_index];
        let mut lower_mb_no_leaves = !motion_blocking_no_leaves
            && y == self.flat_motion_blocking_no_leaves_height_map[hm_index];

        if lower_surface || lower_ocean || lower_mb || lower_mb_no_leaves {
            let bottom_y = self.bottom_y() as i32;
            let default_y = (bottom_y - 1) as i16;
            if lower_surface {
                self.flat_surface_height_map[hm_index] = default_y;
            }
            if lower_ocean {
                self.flat_ocean_floor_height_map[hm_index] = default_y;
            }
            if lower_mb {
                self.flat_motion_blocking_height_map[hm_index] = default_y;
            }
            if lower_mb_no_leaves {
                self.flat_motion_blocking_no_leaves_height_map[hm_index] = default_y;
            }

            for scan_local_y in (0..local_y).rev() {
                let idx = Self::local_pos_to_block_index(local_x, scan_local_y, local_z);
                let Some(&state_id) = self.flat_block_map.get(idx) else {
                    continue;
                };
                if state_id == BlockStateId::AIR {
                    continue;
                }
                let state = state_id.to_state();
                if state.is_air() {
                    continue;
                }
                let scan_y = (bottom_y + scan_local_y) as i16;
                if lower_surface {
                    self.flat_surface_height_map[hm_index] = scan_y;
                    lower_surface = false;
                }
                let block = BlockId::from_state_id(state_id);
                let bm = blocks_movement(state, block);
                if lower_ocean && bm {
                    self.flat_ocean_floor_height_map[hm_index] = scan_y;
                    lower_ocean = false;
                }
                let mb = bm || state.is_liquid();
                if lower_mb && mb {
                    self.flat_motion_blocking_height_map[hm_index] = scan_y;
                    lower_mb = false;
                }
                if lower_mb_no_leaves && mb && !block.has_tag(tag::Block::MINECRAFT_LEAVES) {
                    self.flat_motion_blocking_no_leaves_height_map[hm_index] = scan_y;
                    lower_mb_no_leaves = false;
                }
                if !(lower_surface || lower_ocean || lower_mb || lower_mb_no_leaves) {
                    break;
                }
            }
        }
    }

    #[must_use]
    pub const fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32 {
        match heightmap {
            HeightMap::WorldSurfaceWg => self.top_block_wg_height_exclusive(x, z),
            HeightMap::WorldSurface => self.top_block_height_exclusive(x, z),
            HeightMap::OceanFloorWg => self.ocean_floor_wg_height_exclusive(x, z),
            HeightMap::OceanFloor => self.ocean_floor_height_exclusive(x, z),
            HeightMap::MotionBlocking => self.top_motion_blocking_block_height_exclusive(x, z),
            HeightMap::MotionBlockingNoLeaves => {
                self.top_motion_blocking_block_no_leaves_height_exclusive(x, z)
            }
        }
    }

    pub fn prime_heightmaps(&mut self) {
        let bottom_y = self.generation_bottom_y() as i32;
        let max_populated_y = bottom_y + (self.flat_block_map.len() / CHUNK_AREA) as i32 - 1;
        let top_y = (bottom_y + self.generation_height() as i32 - 1).min(max_populated_y);
        let default_y = (self.bottom_y() as i32 - 1) as i16;

        for lx in 0..16 {
            for lz in 0..16 {
                let index = Self::local_position_to_height_map_index(lx, lz);
                let prev_surface = self.flat_surface_height_map[index];
                let col_top_y = if prev_surface == i16::MIN {
                    top_y
                } else {
                    (prev_surface as i32).min(top_y)
                };
                let mut surface_found = false;
                let mut ocean_floor_found = false;
                let mut motion_blocking_found = false;
                let mut motion_blocking_no_leaves_found = false;

                self.flat_surface_height_map[index] = default_y;
                self.flat_ocean_floor_height_map[index] = default_y;
                self.flat_motion_blocking_height_map[index] = default_y;
                self.flat_motion_blocking_no_leaves_height_map[index] = default_y;

                for y in (bottom_y..=col_top_y).rev() {
                    let block_index = Self::local_pos_to_block_index(lx, y - bottom_y, lz);
                    let Some(&state_id) = self.flat_block_map.get(block_index) else {
                        continue;
                    };
                    if state_id == BlockStateId::AIR {
                        continue;
                    }
                    let state = state_id.to_state();
                    if !state.is_air() {
                        if !surface_found {
                            self.flat_surface_height_map[index] = y as i16;
                            surface_found = true;
                        }
                        let block = BlockId::from_state_id(state_id);
                        let blocks_movement = blocks_movement(state, block);
                        if blocks_movement && !ocean_floor_found {
                            self.flat_ocean_floor_height_map[index] = y as i16;
                            ocean_floor_found = true;
                        }
                        let is_liquid = state.is_liquid();
                        if (blocks_movement || is_liquid) && !motion_blocking_found {
                            self.flat_motion_blocking_height_map[index] = y as i16;
                            motion_blocking_found = true;
                        }
                        if (blocks_movement || is_liquid)
                            && !block.has_tag(tag::Block::MINECRAFT_LEAVES)
                            && !motion_blocking_no_leaves_found
                        {
                            self.flat_motion_blocking_no_leaves_height_map[index] = y as i16;
                            motion_blocking_no_leaves_found = true;
                        }
                    }
                    if surface_found
                        && ocean_floor_found
                        && motion_blocking_found
                        && motion_blocking_no_leaves_found
                    {
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    pub const fn snapshot_wg_heightmaps(&mut self) {
        self.flat_surface_wg_height_map = self.flat_surface_height_map;
        self.flat_ocean_floor_wg_height_map = self.flat_ocean_floor_height_map;
    }

    #[must_use]
    pub const fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        self.flat_surface_height_map[index] as i32 + 1
    }

    #[must_use]
    pub const fn top_block_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        self.flat_surface_wg_height_map[index] as i32 + 1
    }

    #[must_use]
    pub const fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        self.flat_ocean_floor_height_map[index] as i32 + 1
    }

    #[must_use]
    pub const fn ocean_floor_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        self.flat_ocean_floor_wg_height_map[index] as i32 + 1
    }

    #[must_use]
    pub const fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        self.flat_motion_blocking_height_map[index] as i32 + 1
    }

    #[must_use]
    pub const fn top_motion_blocking_block_no_leaves_height_exclusive(
        &self,
        x: i32,
        z: i32,
    ) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        self.flat_motion_blocking_no_leaves_height_map[index] as i32 + 1
    }

    #[inline]
    pub(crate) const fn local_position_to_height_map_index(x: i32, z: i32) -> usize {
        x as usize * CHUNK_DIM as usize + z as usize
    }

    #[inline]
    const fn local_pos_to_block_index(x: i32, y: i32, z: i32) -> usize {
        ((y as usize) >> 4) * BlockPalette::VOLUME
            + (x as usize) * CHUNK_AREA
            + ((y as usize) & 15) * CHUNK_DIM as usize
            + z as usize
    }

    #[inline]
    #[must_use]
    pub const fn local_biome_pos_to_biome_index(&self, x: i32, y: i32, z: i32) -> usize {
        let biome_height = self.height() as usize >> 2;
        biome_height * biome_coords::from_block(CHUNK_DIM as i32) as usize * x as usize
            + biome_coords::from_block(CHUNK_DIM as i32) as usize * y as usize
            + z as usize
    }

    #[inline]
    #[must_use]
    pub fn is_air(&self, local_pos: &Vector3<i32>) -> bool {
        is_air(self.get_block_state(local_pos))
    }

    #[inline]
    #[must_use]
    pub fn get_block_state_raw(&self, x: i32, y: i32, z: i32) -> BlockStateId {
        debug_assert!((0..i32::from(self.height())).contains(&y));
        self.flat_block_map
            .get(Self::local_pos_to_block_index(x, y, z))
            .copied()
            .unwrap_or(BlockStateId::AIR)
    }

    #[inline]
    #[must_use]
    pub fn get_block_state(&self, local_pos: &Vector3<i32>) -> BlockStateId {
        let local_y = local_pos.y - self.bottom_y() as i32;
        if local_y < 0 || local_y >= self.height() as i32 {
            return Block::VOID_AIR.default_state.id;
        }
        self.get_block_state_raw(local_pos.x & 15, local_y, local_pos.z & 15)
    }

    /// Grows `flat_block_map` with air up to the end of the section holding `local_y`. This
    /// happens once per section, so keep it out of the per-block paths.
    #[cold]
    #[inline(never)]
    fn reserve_block_section(&mut self, local_y: i32) {
        let section_end = ((local_y as usize >> 4) + 1) * BlockPalette::VOLUME;
        if self.flat_block_map.capacity() == 0 {
            self.flat_block_map.0 = acquire_flat_block_map();
            self.flat_block_map.clear();
        }
        if section_end > self.flat_block_map.len() {
            if section_end > self.flat_block_map.capacity() {
                let min_cap = section_end.max(12 * BlockPalette::VOLUME);
                let current_len = self.flat_block_map.len();
                self.flat_block_map.reserve(min_cap - current_len);
            }
            self.flat_block_map.resize(section_end, BlockStateId::AIR);
        }
    }

    #[inline]
    pub(crate) const fn mark_emissive_section(&mut self, sec: usize) {
        if sec < 63 {
            self.emissive_sections_mask |= 1u64 << sec;
        } else {
            self.emissive_sections_mask |= 1u64 << 63;
        }
    }

    pub fn set_block_state(&mut self, x: i32, y: i32, z: i32, block_state: &BlockState) {
        let local_x = x & 15;
        let local_y = y - self.bottom_y() as i32;
        let local_z = z & 15;

        if local_y < 0 || local_y >= self.height() as i32 {
            return;
        }

        let index = Self::local_pos_to_block_index(local_x, local_y, local_z);
        if index >= self.flat_block_map.len() {
            if block_state.id == BlockStateId::AIR {
                return;
            }
            self.reserve_block_section(local_y);
        } else if self.flat_block_map[index] == block_state.id {
            return;
        }
        self.flat_block_map[index] = block_state.id;
        if block_state.luminance != 0 {
            self.mark_emissive_section((local_y as usize) >> 4);
        }

        let hm_index = Self::local_position_to_height_map_index(local_x, local_z);
        self.update_height_map_column(hm_index, local_x, local_y, local_z, y as i16, block_state);
    }

    #[inline]
    #[must_use]
    pub fn get_biome(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        Biome::from_id(self.get_biome_id(x, y, z)).unwrap_or(&Biome::PLAINS)
    }

    #[inline]
    #[must_use]
    pub fn get_biome_id(&self, x: i32, y: i32, z: i32) -> u8 {
        let index = self.local_biome_pos_to_biome_index(
            x & 3,
            y - biome_coords::from_block(self.bottom_y() as i32),
            z & 3,
        );
        self.flat_biome_map[index]
    }

    pub fn step_to_biomes(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Empty);
        if let Some(terrain) = &generator.continental {
            self.populate_continental_biomes(terrain);
        } else {
            let mut multi_noise_sampler =
                MultiNoiseSampler::generate(&generator.base_router.multi_noise);
            self.populate_biomes(generator, &mut multi_noise_sampler);
        }
        self.stage = StagedChunkEnum::Biomes;
    }

    fn populate_continental_biomes(
        &mut self,
        terrain: &crate::generation::continental::ContinentalTerrain,
    ) {
        let start_block_x = chunk_pos::start_block_x(self.x);
        let start_block_z = chunk_pos::start_block_z(self.z);
        let min_y = i32::from(self.bottom_y());
        let min_biome_y = biome_coords::from_block(min_y);
        let biome_height = biome_coords::from_block(i32::from(self.height()));
        let biomes_per_xz = biome_coords::from_block(CHUNK_DIM as i32);

        for bx in 0..biomes_per_xz {
            let world_x = start_block_x + biome_coords::to_block(bx) + 2;
            for bz in 0..biomes_per_xz {
                let world_z = start_block_z + biome_coords::to_block(bz) + 2;
                let col = terrain.sample_column(world_x, world_z);
                let cave_biome = if col.moisture > 0.65 {
                    Some(Biome::LUSH_CAVES.id)
                } else if col.moisture < 0.35 {
                    Some(Biome::DRIPSTONE_CAVES.id)
                } else {
                    None
                };
                for by in 0..biome_height {
                    let world_y = biome_coords::to_block(min_biome_y + by);
                    let id = if world_y < 24 && world_y < col.surface_y - 16 {
                        cave_biome.unwrap_or(col.biome_id)
                    } else {
                        col.biome_id
                    };
                    let idx = self.local_biome_pos_to_biome_index(bx, by, bz);
                    self.flat_biome_map[idx] = id;
                }
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn step_to_noise(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::StructureReferences);
        if let Some(terrain) = &generator.continental {
            self.populate_continental_noise(terrain);
            self.stage = StagedChunkEnum::Noise;
            return;
        }
        let settings = generator.settings;
        let generation_shape = &settings.shape;
        let start_x = start_block_x(self.x);
        let start_z = start_block_z(self.z);

        let sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );

        let mut beardifier_structures = Vec::new();
        let mut beardifier_junctions = Vec::new();
        let mut any_piece_bounding_box: Option<BlockBox> = None;

        let chunk_start_x = self.start_block_x();
        let chunk_start_z = self.start_block_z();
        let mut seen_collectors: Vec<&Arc<Mutex<StructurePiecesCollector>>> = Vec::new();

        for (key, collector) in self
            .structure_starts
            .iter()
            .map(|(k, inst)| {
                let col = match inst {
                    StructureInstance::Start(pos) => &pos.collector,
                    StructureInstance::Reference(collector) => collector,
                };
                (k, col)
            })
            .chain(self.structure_references.iter().map(|(k, col)| (k, col)))
        {
            if seen_collectors
                .iter()
                .any(|seen| Arc::ptr_eq(seen, collector))
            {
                continue;
            }
            seen_collectors.push(collector);
            let structure = pumpkin_data::structures::Structure::get(key);
            let terrain_adaptation = structure.terrain_adaptation;

            // Vanilla strictly skips filtering Beardifier parts if adaptation is None early-on
            if terrain_adaptation == pumpkin_data::structures::TerrainAdaptation::None {
                continue;
            }

            let collector = collector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for piece in &collector.pieces {
                let bounding_box = piece.get_structure_piece().bounding_box;

                // Match `piece.isCloseToChunk(chunkPos, 12)`
                // Validates if an expansion 12 blocks out covers the chunk borders
                if !bounding_box.intersects_raw_xz(
                    chunk_start_x - 12,
                    chunk_start_z - 12,
                    chunk_start_x + 15 + 12,
                    chunk_start_z + 15 + 12,
                ) {
                    continue;
                }

                let mut ground_level_delta = 0;

                if let Some(jigsaw_piece) = piece.as_any().downcast_ref::<crate::generation::structure::structures::jigsaw::PoolElementStructurePiece>() {
                    // Java only adds to rigids if projection is RIGID
                    if jigsaw_piece.projection == crate::generation::structure::structures::jigsaw::JigsawProjection::Rigid {
                        ground_level_delta = jigsaw_piece.ground_level_delta;
                        any_piece_bounding_box = any_piece_bounding_box.map_or(Some(bounding_box), |mut b| {
                            b.encompass(&bounding_box);
                            Some(b)
                        });

                        beardifier_structures.push(
                            crate::generation::noise::router::density_function::beardifier::BeardifierStructure {
                                bounding_box,
                                terrain_adaptation,
                                ground_level_delta,
                            },
                        );
                    }

                    for j in &jigsaw_piece.junctions {
                        let j_x = j.source_x;
                        let j_z = j.source_z;
                        // Junction bounds filter (match vanilla proximity checks)
                        if j_x > chunk_start_x - 12
                            && j_z > chunk_start_z - 12
                            && j_x < chunk_start_x + 15 + 12
                            && j_z < chunk_start_z + 15 + 12
                        {
                            beardifier_junctions.push(
                                crate::generation::noise::router::density_function::beardifier::BeardifierJunction {
                                    x: j_x,
                                    ground_y: j.source_ground_y,
                                    z: j_z,
                                },
                            );
                            let junction_box = BlockBox::from_pos(BlockPos::new(j_x, j.source_ground_y, j_z));
                            any_piece_bounding_box = any_piece_bounding_box.map_or(Some(junction_box), |mut b| {
                                b.encompass(&junction_box);
                                Some(b)
                            });
                        }
                    }
                } else {
                    any_piece_bounding_box = any_piece_bounding_box.map_or(Some(bounding_box), |mut b| {
                        b.encompass(&bounding_box);
                        Some(b)
                    });

                    beardifier_structures.push(
                        crate::generation::noise::router::density_function::beardifier::BeardifierStructure {
                            bounding_box,
                            terrain_adaptation,
                            ground_level_delta,
                        },
                    );
                }
            }
        }

        let affected_box = any_piece_bounding_box.map(|b| b.expand(24, 24, 24));

        // Phase 7 unchained: disable WorldAquiferSampler (3x3x3 Voronoi + 3D noise);
        // `populate_noise` uses the fast top-down surface-ocean / dry-caves / deep-lava path.
        let mut noise_sampler = ChunkNoiseGenerator::new(
            &generator.base_router.noise,
            &generator.random_config,
            DensityVolume::with_block_step(
                CHUNK_DIM as usize,
                generation_shape.height as usize,
                CHUNK_DIM as usize,
                start_x,
                i32::from(generation_shape.min_y),
                start_z,
            ),
            generation_shape,
            sampler,
            false,
            false,
            beardifier_structures,
            beardifier_junctions,
            affected_box,
        );

        let surface_config = SurfaceHeightSamplerBuilderOptions::new(
            generation_shape.min_y as i32,
            generation_shape.max_y() as i32,
            generation_shape.vertical_cell_block_count() as usize,
        );
        let mut surface_height_estimate_sampler = SurfaceHeightEstimateSampler::generate_shared(
            &generator.base_router.surface_estimator,
            &surface_config,
            &generator.surface_height_cache,
        );
        self.populate_noise(
            generator,
            &mut noise_sampler,
            &generator.random_config.ore_random_deriver,
            &mut surface_height_estimate_sampler,
        );
        self.aquifer_sampler = noise_sampler.into_aquifer();

        self.stage = StagedChunkEnum::Noise;
    }

    pub(crate) fn step_to_surface(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        surface_biomes: &SurfaceBiomeNeighborhood,
    ) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Noise);
        if let Some(terrain) = &generator.continental {
            let start_x = start_block_x(self.x);
            let start_z = start_block_z(self.z);
            self.build_surface_continental(
                terrain,
                start_x,
                start_z,
                generator.settings.shape.min_y,
            );
            self.stage = StagedChunkEnum::Surface;
            return;
        }
        let generation_shape = &generator.settings.shape;
        let surface_config = SurfaceHeightSamplerBuilderOptions::new(
            generation_shape.min_y as i32,
            generation_shape.max_y() as i32,
            generation_shape.vertical_cell_block_count() as usize,
        );
        let mut surface_height_estimate_sampler = SurfaceHeightEstimateSampler::generate_shared(
            &generator.base_router.surface_estimator,
            &surface_config,
            &generator.surface_height_cache,
        );

        self.build_surface(
            generator,
            surface_biomes,
            &mut surface_height_estimate_sampler,
        );
        self.stage = StagedChunkEnum::Surface;
    }

    pub fn step_to_carvers(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Surface);
        super::carver::carve(self, generator);

        self.prime_heightmaps();
        self.snapshot_wg_heightmaps();
        self.stage = StagedChunkEnum::Carvers;
    }

    pub fn populate_biomes(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        multi_noise_sampler: &mut MultiNoiseSampler,
    ) {
        if let Some(terrain) = &generator.continental {
            self.populate_continental_biomes(terrain);
            return;
        }
        let start_block_x = start_block_x(self.x);
        let start_block_z = start_block_z(self.z);

        let start_biome_x = biome_coords::from_block(start_block_x);
        let start_biome_z = biome_coords::from_block(start_block_z);

        match generator.biome_supplier {
            crate::biome::ActiveBiomeSupplier::Fixed(fixed) => {
                self.flat_biome_map.fill(fixed.biome.id);
            }
            crate::biome::ActiveBiomeSupplier::End(end) => {
                let biome = end.biome(start_biome_x, 0, start_biome_z, multi_noise_sampler);
                self.flat_biome_map.fill(biome.id);
            }
            crate::biome::ActiveBiomeSupplier::MultiNoise(multi) => {
                let min_y = self.bottom_y();
                let bottom_section = section_coords::block_to_section(min_y as i32);
                let top_section =
                    section_coords::block_to_section(min_y as i32 + self.height() as i32 - 1);
                let min_biome_y = biome_coords::from_block(min_y as i32);

                let biome_step = biome_coords::to_block(1);
                multi_noise_sampler.fill_volume(DensityVolume::new(
                    biome_coords::from_block(CHUNK_DIM as i32) as usize,
                    biome_coords::from_block(self.height() as i32) as usize,
                    biome_coords::from_block(CHUNK_DIM as i32) as usize,
                    start_block_x,
                    min_y as i32,
                    start_block_z,
                    biome_step,
                    biome_step,
                    biome_step,
                ));

                let biomes_per_section = biome_coords::from_block(CHUNK_DIM as i32);
                for i in bottom_section..=top_section {
                    let start_block_y = section_coords::section_to_block(i);
                    let start_biome_y = biome_coords::from_block(start_block_y);
                    for x in 0..biomes_per_section {
                        for y in 0..biomes_per_section {
                            for z in 0..biomes_per_section {
                                let biome = multi.biome(
                                    start_biome_x + x,
                                    start_biome_y + y,
                                    start_biome_z + z,
                                    multi_noise_sampler,
                                );
                                let index = self.local_biome_pos_to_biome_index(
                                    x,
                                    start_biome_y + y - min_biome_y,
                                    z,
                                );
                                self.flat_biome_map[index] = biome.id;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Populates terrain stone, oceans/rivers, heightmaps, and fast 3D underground dry caves
    /// using the Epic Continental generator (Phase 8).
    #[expect(clippy::too_many_lines)]
    fn populate_continental_noise(
        &mut self,
        terrain: &crate::generation::continental::ContinentalTerrain,
    ) {
        use crate::generation::continental::{DEEP_LAVA_LEVEL, SEA_LEVEL};

        let start_x = start_block_x(self.x);
        let start_z = start_block_z(self.z);
        let bottom_y = i32::from(self.bottom_y());
        let chunk_height = i32::from(self.height());
        let max_world_y = bottom_y + chunk_height - 1;

        let stone_id = Block::STONE.default_state.id;
        let water_id = Block::WATER.default_state.id;
        let lava_id = Block::LAVA.default_state.id;
        let lava_lum = Block::LAVA.default_state.luminance;

        // 1. Sample 16x16 ReTerraForged columns with a single tile lookup (zero heap alloc via TLS).
        thread_local! {
            static COL_SCRATCH: std::cell::RefCell<Vec<crate::generation::continental::ColumnSample>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let mut heights = [0i32; 256];
        let mut is_water_col = [false; 256];
        let mut max_surface_y = bottom_y;
        let mut highest_non_air_y = bottom_y;

        COL_SCRATCH.with(|cell| {
            let mut cols = cell.borrow_mut();
            terrain.fill_chunk_columns(self.x, self.z, &mut cols);
            for (idx, col) in cols.iter().enumerate() {
                let sy = col.surface_y.clamp(bottom_y, max_world_y);
                heights[idx] = sy;
                is_water_col[idx] = col.is_ocean || col.is_river;
                if sy > max_surface_y {
                    max_surface_y = sy;
                }
                let col_top = if sy < SEA_LEVEL { SEA_LEVEL } else { sy };
                if col_top > highest_non_air_y {
                    highest_non_air_y = col_top;
                }
            }
        });

        // Pre-allocate `flat_block_map` up to the highest solid/water section once.
        let top_local_y = (highest_non_air_y - bottom_y).clamp(0, chunk_height - 1);
        if Self::local_pos_to_block_index(15, top_local_y, 15) >= self.flat_block_map.len() {
            self.reserve_block_section(top_local_y);
        }

        // 2. Sample 3D underground cave density on a 4x4x4 coarse grid ONLY below `max_surface_y - 4`.
        // Reuses a per-thread scratch buffer for zero per-chunk heap allocations.
        thread_local! {
            static CAVE_GRID_SCRATCH: std::cell::RefCell<Vec<f32>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }

        let cave_max_y = (max_surface_y - 4).clamp(bottom_y, max_world_y);
        let cave_span_y = (cave_max_y - bottom_y).max(0);
        let cells_y = ((cave_span_y + 3) / 4).max(1) as usize;
        let grid_y = cells_y + 1;
        let grid_len = 5 * 5 * grid_y;

        CAVE_GRID_SCRATCH.with(|cell| {
            let mut cave_grid = cell.borrow_mut();
            cave_grid.clear();
            cave_grid.resize(grid_len, 1.0f32);

            if cave_span_y > 4 {
                for cz in 0..5usize {
                    let wz = start_z + (cz as i32) * 4;
                    for cx in 0..5usize {
                        let wx = start_x + (cx as i32) * 4;
                        let base = (cz * 5 + cx) * grid_y;
                        for cy in 0..grid_y {
                            let wy = bottom_y + (cy as i32) * 4;
                            cave_grid[base + cy] =
                                terrain.sample_cave_density(wx, wy, wz, max_surface_y);
                        }
                    }
                }
            }

            // 3. Fill each column: solid stone, carved dry interconnected caves + deep lava, and water.
            for local_z in 0..16i32 {
                let cz = (local_z >> 2) as usize;
                let az = (local_z & 3) as f32 * 0.25;
                for local_x in 0..16i32 {
                    let cx = (local_x >> 2) as usize;
                    let ax = (local_x & 3) as f32 * 0.25;
                    let col_idx = (local_z * 16 + local_x) as usize;
                    let surface_y = heights[col_idx];
                    let margin = if is_water_col[col_idx] { 10 } else { 6 };
                    let carve_top_y = (surface_y - margin).min(cave_max_y);

                    let b00 = (cz * 5 + cx) * grid_y;
                    let b10 = (cz * 5 + cx + 1) * grid_y;
                    let b01 = ((cz + 1) * 5 + cx) * grid_y;
                    let b11 = ((cz + 1) * 5 + cx + 1) * grid_y;

                    // Fill solid rock & carved caves up to `surface_y`.
                    for wy in bottom_y..=surface_y {
                        let local_y = wy - bottom_y;
                        let flat_idx = Self::local_pos_to_block_index(local_x, local_y, local_z);
                        let carved = if wy > bottom_y + 4 && wy <= carve_top_y {
                            let cy = ((local_y >> 2) as usize).min(cells_y - 1);
                            let ay = (local_y & 3) as f32 * 0.25;
                            let v00 = cave_grid[b00 + cy]
                                + az * (cave_grid[b01 + cy] - cave_grid[b00 + cy]);
                            let v01 = cave_grid[b00 + cy + 1]
                                + az * (cave_grid[b01 + cy + 1] - cave_grid[b00 + cy + 1]);
                            let v10 = cave_grid[b10 + cy]
                                + az * (cave_grid[b11 + cy] - cave_grid[b10 + cy]);
                            let v11 = cave_grid[b10 + cy + 1]
                                + az * (cave_grid[b11 + cy + 1] - cave_grid[b10 + cy + 1]);
                            let v0 = v00 + ax * (v10 - v00);
                            let v1 = v01 + ax * (v11 - v01);
                            (v0 + ay * (v1 - v0)) < 0.0
                        } else {
                            false
                        };

                        if carved {
                            if wy < DEEP_LAVA_LEVEL {
                                self.flat_block_map[flat_idx] = lava_id;
                                if lava_lum != 0 {
                                    self.mark_emissive_section((local_y as usize) >> 4);
                                }
                            }
                        } else {
                            self.flat_block_map[flat_idx] = stone_id;
                        }
                    }

                    // Fill ocean/river water column up to SEA_LEVEL.
                    if surface_y < SEA_LEVEL {
                        let water_top = SEA_LEVEL.min(max_world_y);
                        for wy in (surface_y + 1)..=water_top {
                            let local_y = wy - bottom_y;
                            let flat_idx =
                                Self::local_pos_to_block_index(local_x, local_y, local_z);
                            self.flat_block_map[flat_idx] = water_id;
                        }
                    }

                    // Update all 4 heightmaps directly in O(1).
                    let hm_index = Self::local_position_to_height_map_index(local_x, local_z);
                    let top_inclusive = surface_y.max(SEA_LEVEL).min(max_world_y) as i16;
                    let ocean_inclusive = surface_y as i16;
                    self.flat_surface_height_map[hm_index] = top_inclusive;
                    self.flat_ocean_floor_height_map[hm_index] = ocean_inclusive;
                    self.flat_motion_blocking_height_map[hm_index] = top_inclusive;
                    self.flat_motion_blocking_no_leaves_height_map[hm_index] = top_inclusive;
                }
            }
        });
    }

    /// `ReTerraForged` 0.0.36 geological strata & eroded cliff surface builder.
    #[expect(clippy::too_many_lines)]
    fn build_surface_continental(
        &mut self,
        terrain: &crate::generation::continental::ContinentalTerrain,
        start_x: i32,
        start_z: i32,
        min_y: i8,
    ) {
        use crate::generation::continental::fast_pos_hash;

        let stone_id = Block::STONE.default_state.id;
        let deepslate_id = Block::DEEPSLATE.default_state.id;
        let bedrock_id = Block::BEDROCK.default_state.id;
        let water_id = Block::WATER.default_state.id;
        let lava_id = Block::LAVA.default_state.id;
        let snow_layer_id = Block::SNOW.default_state.id;

        let min_y_i32 = i32::from(min_y);
        let chunk_height = i32::from(self.height());
        let max_world_y = min_y_i32 + chunk_height - 1;

        // Fetch all 256 post-erosion columns with a single tile cache lookup.
        let mut cols = Vec::with_capacity(256);
        terrain.fill_chunk_columns(self.x, self.z, &mut cols);

        // Pre-compute any Guildmark V2 real starter masonry (Capital walls/gates/bastions/keep,
        // Village crossroads well, or built Era V World-Wonder spires) for this chunk!
        let is_v2 = terrain.worldgen_version() == guildmark_world::WorldgenVersion::V2;
        let chunk_regions = if is_v2 {
            terrain.world().chunk_regions(self.x, self.z)
        } else {
            Vec::new()
        };
        let wonders_mask = crate::generation::continental::env_wonders_mask();
        let mut struct_spans: [Option<guildmark_world::ChunkStructureSpan>; 256] = [None; 256];
        let mut max_struct_top_y: Option<i32> = None;
        if is_v2 && !chunk_regions.is_empty() {
            let world_era = if wonders_mask != 0 { 5 } else { 1 };
            for lz in 0..16i32 {
                let z = start_z + lz;
                for lx in 0..16i32 {
                    let x = start_x + lx;
                    let idx = (lz * 16 + lx) as usize;
                    if let Some(span) = guildmark_world::sample_chunk_structure(
                        &chunk_regions,
                        x,
                        z,
                        cols[idx].surface_y,
                        world_era,
                        wonders_mask,
                    ) {
                        let top = span
                            .roof_top_y
                            .unwrap_or(span.wall_top_y)
                            .max(span.wall_top_y)
                            + i32::from(span.place_lantern);
                        let clamped = top.min(max_world_y);
                        max_struct_top_y = Some(max_struct_top_y.map_or(clamped, |m| m.max(clamped)));
                        struct_spans[idx] = Some(span);
                    }
                }
            }
        }

        // Ensure snow layers, Wardfire shrine pillars, and Capital starter masonry have sections.
        let max_above_y = cols
            .iter()
            .filter(|c| {
                (c.rtf.has_snow && c.rtf.snow_layers > 0)
                    || matches!(
                        c.gm.landmark,
                        guildmark_world::LandmarkSurface::WardfireDais { .. }
                    )
                    || c.gm.region.kind == Some(guildmark_world::RegionKind::Marsh)
            })
            .map(|c| (c.surface_y + 2).min(max_world_y))
            .max()
            .into_iter()
            .chain(max_struct_top_y)
            .max();
        if let Some(top_above_y) = max_above_y {
            let local_y = (top_above_y - min_y_i32).clamp(0, chunk_height - 1);
            if Self::local_pos_to_block_index(15, local_y, 15) >= self.flat_block_map.len() {
                self.reserve_block_section(local_y);
            }
        }
        let map_len = self.flat_block_map.len();

        for local_z in 0..16i32 {
            let z = start_z + local_z;
            for local_x in 0..16i32 {
                let x = start_x + local_x;
                let col = cols[(local_z * 16 + local_x) as usize];
                let surf = terrain.surface_blocks(&col, x, z);

                let top_block = self.top_block_height_exclusive(local_x, local_z);
                let max_y = top_block.min(max_world_y);
                if max_y < min_y_i32 {
                    continue;
                }

                // 1. Paint top `surface_depth` solid stone blocks with ReTerraForged surface & strata.
                let mut submerged = false;
                let mut stone_depth = 0u8;
                let mut placed_top_y: Option<i32> = None;
                for y in (min_y_i32..=max_y).rev() {
                    let local_y = y - min_y_i32;
                    let flat_idx = Self::local_pos_to_block_index(local_x, local_y, local_z);
                    if flat_idx >= map_len {
                        continue;
                    }
                    let state_id = self.flat_block_map[flat_idx];
                    if state_id == BlockStateId::AIR {
                        if stone_depth > 0 {
                            break;
                        }
                        submerged = false;
                        continue;
                    }
                    if state_id == water_id || state_id == lava_id {
                        submerged = true;
                        continue;
                    }
                    if state_id != stone_id {
                        stone_depth += 1;
                        if stone_depth >= surf.surface_depth {
                            break;
                        }
                        continue;
                    }

                    stone_depth += 1;
                    if stone_depth == 1 && !submerged {
                        placed_top_y = Some(y);
                    }
                    let replacement = if surf.use_strata_rock {
                        terrain.rock_block_at(x, y, z, col.surface_y, col.rtf.terrain)
                    } else if stone_depth == 1 {
                        if submerged {
                            surf.underwater_id
                        } else {
                            surf.top_id
                        }
                    } else if stone_depth == surf.surface_depth {
                        surf.deep_id
                    } else {
                        surf.under_id
                    };

                    if replacement != stone_id {
                        self.flat_block_map[flat_idx] = replacement;
                    }
                    if stone_depth >= surf.surface_depth {
                        break;
                    }
                }

                // Optional above-surface accents (Wardfire shrine, marsh bog lanterns/moss) or snow.
                if let Some(ty) = placed_top_y {
                    if let Some(first_id) = surf.above_first
                        && ty < max_world_y
                    {
                        let idx1 = Self::local_pos_to_block_index(
                            local_x,
                            ty + 1 - min_y_i32,
                            local_z,
                        );
                        if idx1 < map_len && self.flat_block_map[idx1] == BlockStateId::AIR {
                            self.flat_block_map[idx1] = first_id;
                        }
                        if let Some(second_id) = surf.above_second
                            && ty + 2 <= max_world_y
                        {
                            let idx2 = Self::local_pos_to_block_index(
                                local_x,
                                ty + 2 - min_y_i32,
                                local_z,
                            );
                            if idx2 < map_len && self.flat_block_map[idx2] == BlockStateId::AIR {
                                self.flat_block_map[idx2] = second_id;
                            }
                        }
                    } else if surf.place_snow_layer && ty < max_world_y {
                        let above_local = ty + 1 - min_y_i32;
                        let above_idx =
                            Self::local_pos_to_block_index(local_x, above_local, local_z);
                        if above_idx < map_len
                            && self.flat_block_map[above_idx] == BlockStateId::AIR
                        {
                            self.flat_block_map[above_idx] = snow_layer_id;
                        }
                    }
                }

                // 1b. Guildmark V2 real playable Capital walls/gates/bastions/keep & Village wells
                //     (1-to-1 with PunyHorizon far-LOD silhouettes!).
                if let Some(span) = struct_spans[(local_z * 16 + local_x) as usize] {
                    use crate::generation::continental::silhouette_material_to_state;
                    let lantern_id = Block::LANTERN.default_state.id;
                    let start_y = span.start_y.max(min_y_i32);
                    let wall_top = span.wall_top_y.min(max_world_y);
                    for y in start_y..=wall_top {
                        let ly = y - min_y_i32;
                        let idx = Self::local_pos_to_block_index(local_x, ly, local_z);
                        if idx < map_len {
                            self.flat_block_map[idx] =
                                silhouette_material_to_state(span.wall_material, x, y, z);
                        }
                    }
                    let mut top_placed = wall_top;
                    if let Some(roof_top) = span.roof_top_y {
                        let rt = roof_top.min(max_world_y);
                        for y in (wall_top + 1).max(start_y)..=rt {
                            let ly = y - min_y_i32;
                            let idx = Self::local_pos_to_block_index(local_x, ly, local_z);
                            if idx < map_len {
                                self.flat_block_map[idx] =
                                    silhouette_material_to_state(span.roof_material, x, y, z);
                            }
                        }
                        top_placed = top_placed.max(rt);
                    }
                    if span.place_lantern && top_placed < max_world_y {
                        let ly = top_placed + 1 - min_y_i32;
                        let idx = Self::local_pos_to_block_index(local_x, ly, local_z);
                        if idx < map_len {
                            self.flat_block_map[idx] = lantern_id;
                        }
                    }
                }

                // 2. Fast deepslate transition (y <= 7), CRYSTAL deep cavern veins, and bedrock floor.
                let deep_top = max_y.min(12);
                let in_crystal_cell = terrain.worldgen_version()
                    == guildmark_world::WorldgenVersion::V2
                    && terrain.underground_region(x, 0, z, col.surface_y)
                        == Some(guildmark_world::RegionKind::Crystal);
                let amethyst_id = Block::AMETHYST_BLOCK.default_state.id;
                let calcite_id = Block::CALCITE.default_state.id;
                if deep_top >= min_y_i32 {
                    for y in (min_y_i32..=deep_top).rev() {
                        let local_y = y - min_y_i32;
                        let flat_idx = Self::local_pos_to_block_index(local_x, local_y, local_z);
                        if flat_idx >= map_len {
                            continue;
                        }
                        let state_id = self.flat_block_map[flat_idx];
                        if y <= min_y_i32 + 4
                            && (y == min_y_i32
                                || (fast_pos_hash(x, y, z) % 5) < (min_y_i32 + 5 - y) as u32)
                        {
                            self.flat_block_map[flat_idx] = bedrock_id;
                            continue;
                        }
                        if in_crystal_cell && state_id == stone_id && y < col.surface_y - 26 {
                            let above_air = y < max_world_y
                                && Self::local_pos_to_block_index(local_x, local_y + 1, local_z)
                                    < map_len
                                && self.flat_block_map[Self::local_pos_to_block_index(
                                    local_x,
                                    local_y + 1,
                                    local_z,
                                )] == BlockStateId::AIR;
                            if above_air {
                                let ch = fast_pos_hash(x, y, z) & 7;
                                if ch <= 1 {
                                    self.flat_block_map[flat_idx] = amethyst_id;
                                    continue;
                                } else if ch == 2 {
                                    self.flat_block_map[flat_idx] = calcite_id;
                                    continue;
                                }
                            }
                        }
                        if y <= 7
                            && state_id == stone_id
                            && (y <= 0 || (fast_pos_hash(x, y, z) & 7) < (8 - y) as u32)
                        {
                            self.flat_block_map[flat_idx] = deepslate_id;
                        }
                    }
                }
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn populate_noise(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        noise_sampler: &mut ChunkNoiseGenerator,
        ore_random_deriver: &XoroshiroSplitter,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) {
        let volume = *noise_sampler.volume();
        let densities = {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkGenNoiseRouter);
            noise_sampler.sample_density()
        };

        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkGenNoiseAquifer);
        let ore_veins = noise_sampler.ore_veins_enabled();
        let air_skip_above_y = noise_sampler.air_skip_above_y(surface_height_estimate_sampler);

        let default_block = generator.default_block;
        let default_state_id = default_block.id;
        let default_is_not_air = !default_block.is_air();
        let default_block_id = BlockId::from_state_id(default_state_id);
        let default_is_ocean =
            default_is_not_air && blocks_movement(default_block, default_block_id);
        let default_is_mb = default_is_ocean || default_block.is_liquid();
        let default_is_mb_no_leaves =
            default_is_mb && !default_block_id.has_tag(tag::Block::MINECRAFT_LEAVES);

        let bottom_y = self.bottom_y() as i32;
        let chunk_height = self.height() as i32;
        let sea_level = generator.settings.sea_level;
        let default_fluid = generator.settings.default_fluid;
        let fast_overworld_fluid = !ore_veins && default_fluid.id == Block::WATER.default_state.id;
        let lava_state = Block::LAVA.default_state;

        // Pre-size `flat_block_map` up to the highest section that has any solid block or fluid.
        // We walk strictly top-down per column, so any out-of-bounds write reserves once per section.
        for z in 0..volume.size_z {
            let block_z = volume.block_z(z);
            let local_z = block_z & 15;
            for x in 0..volume.size_x {
                let block_x = volume.block_x(x);
                let local_x = block_x & 15;
                let hm_index = Self::local_position_to_height_map_index(local_x, local_z);
                let mut hm_surface = self.flat_surface_height_map[hm_index];
                let mut hm_ocean = self.flat_ocean_floor_height_map[hm_index];
                let mut hm_mb = self.flat_motion_blocking_height_map[hm_index];
                let mut hm_mb_no_leaves = self.flat_motion_blocking_no_leaves_height_map[hm_index];
                let mut hm_done = false;
                let mut seen_solid = false;
                let col_base = (x + z * volume.size_x) * volume.size_y;

                for y in (0..volume.size_y).rev() {
                    let block_y = volume.block_y(y);
                    let density = densities.density[col_base + y];
                    let block_state = if fast_overworld_fluid {
                        if density > 0.0 {
                            seen_solid = true;
                            default_block
                        } else if !seen_solid {
                            if block_y < sea_level {
                                default_fluid
                            } else {
                                continue;
                            }
                        } else if block_y < -54 {
                            lava_state
                        } else {
                            continue;
                        }
                    } else if !ore_veins && density > 0.0 {
                        default_block
                    } else if let Some(skip_y) = air_skip_above_y
                        && density <= 0.0
                        && block_y > skip_y
                    {
                        continue;
                    } else {
                        noise_sampler
                            .sample_block_state(
                                ore_random_deriver,
                                &Vector3::new(block_x, block_y, block_z),
                                density,
                                densities.vein_sample(col_base + y).as_ref(),
                                surface_height_estimate_sampler,
                            )
                            .unwrap_or(default_block)
                    };

                    // Noise is the first stage to place blocks, so air is already there.
                    let state_id = block_state.id;
                    if state_id == BlockStateId::AIR {
                        continue;
                    }

                    let local_y = block_y - bottom_y;
                    if local_y < 0 || local_y >= chunk_height {
                        continue;
                    }
                    let flat_index = Self::local_pos_to_block_index(local_x, local_y, local_z);
                    if flat_index >= self.flat_block_map.len() {
                        self.reserve_block_section(local_y);
                    }
                    self.flat_block_map[flat_index] = state_id;
                    if block_state.luminance != 0 {
                        self.mark_emissive_section((local_y as usize) >> 4);
                    }

                    if !hm_done {
                        let y_i16 = block_y as i16;
                        if state_id == default_state_id {
                            if default_is_not_air && y_i16 > hm_surface {
                                hm_surface = y_i16;
                            }
                            if default_is_ocean && y_i16 > hm_ocean {
                                hm_ocean = y_i16;
                            }
                            if default_is_mb && y_i16 > hm_mb {
                                hm_mb = y_i16;
                            }
                            if default_is_mb_no_leaves && y_i16 > hm_mb_no_leaves {
                                hm_mb_no_leaves = y_i16;
                            }
                        } else if !block_state.is_air() {
                            if y_i16 > hm_surface {
                                hm_surface = y_i16;
                            }
                            let bid = BlockId::from_state_id(state_id);
                            let is_ocean = blocks_movement(block_state, bid);
                            let is_mb = is_ocean || block_state.is_liquid();
                            if is_ocean && y_i16 > hm_ocean {
                                hm_ocean = y_i16;
                            }
                            if is_mb && y_i16 > hm_mb {
                                hm_mb = y_i16;
                            }
                            if is_mb
                                && !bid.has_tag(tag::Block::MINECRAFT_LEAVES)
                                && y_i16 > hm_mb_no_leaves
                            {
                                hm_mb_no_leaves = y_i16;
                            }
                        }
                        if hm_ocean >= y_i16 && hm_mb_no_leaves >= y_i16 {
                            hm_done = true;
                        }
                    }
                }

                self.flat_surface_height_map[hm_index] = hm_surface;
                self.flat_ocean_floor_height_map[hm_index] = hm_ocean;
                self.flat_motion_blocking_height_map[hm_index] = hm_mb;
                self.flat_motion_blocking_no_leaves_height_map[hm_index] = hm_mb_no_leaves;
            }
        }
    }

    pub fn spawn_mobs<T: GenerationCache>(cache: &mut T, block_registry: &dyn WorldPortalExt) {
        let chunk = cache.get_center_chunk();
        if chunk.stage >= StagedChunkEnum::Spawn {
            return;
        }
        debug_assert_eq!(chunk.stage, StagedChunkEnum::Lighting);

        let biome = chunk.get_terrain_gen_biome(
            section_to_block(chunk.x),
            chunk.bottom_y() as i32 + chunk.height() as i32 - 1,
            section_to_block(chunk.z),
        );
        let x = chunk.x;
        let z = chunk.z;

        block_registry.spawn_mobs_for_chunk_generation(cache, biome, x, z);

        let center = cache.get_center_chunk_mut();
        let entities = center
            .take_pending_structure_entities()
            .into_iter()
            .map(|nbt| {
                let entity_biome = structure_entity_position(&nbt)
                    .map_or(biome, |(x, y, z)| center.get_terrain_gen_biome(x, y, z));
                (nbt, entity_biome)
            })
            .collect();
        block_registry.spawn_structure_entities(entities);

        cache.get_center_chunk_mut().stage = StagedChunkEnum::Spawn;
    }

    #[must_use]
    pub fn get_terrain_gen_biome_id(&self, x: i32, y: i32, z: i32) -> u8 {
        let biome_pos = self.get_terrain_gen_biome_pos(x, y, z);

        self.get_biome_id(biome_pos.x, biome_pos.y, biome_pos.z)
    }

    #[must_use]
    pub(crate) fn get_terrain_gen_biome_pos(&self, x: i32, y: i32, z: i32) -> Vector3<i32> {
        biome::get_biome_blend(
            self.bottom_y(),
            self.height(),
            self.biome_mixer_seed,
            x,
            y,
            z,
        )
    }

    pub(crate) fn get_terrain_gen_biome_id_from_neighborhood(
        &self,
        surface_biomes: &SurfaceBiomeNeighborhood,
        x: i32,
        y: i32,
        z: i32,
    ) -> Option<u8> {
        let biome_pos = self.get_terrain_gen_biome_pos(x, y, z);

        if biome_pos.x >> 2 == self.x && biome_pos.z >> 2 == self.z {
            return Some(self.get_biome_id(biome_pos.x, biome_pos.y, biome_pos.z));
        }

        surface_biomes.get_biome_id(biome_pos.x, biome_pos.y, biome_pos.z)
    }

    #[must_use]
    pub fn get_terrain_gen_biome(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        Biome::from_id(self.get_terrain_gen_biome_id(x, y, z)).unwrap_or(&Biome::PLAINS)
    }

    /// Fast biome-LUT Overworld surface builder (Phase 7 unchained).
    ///
    /// Replaces per-voxel `CompiledSurfaceRule` evaluation, Xoroshiro gradients, and noise ore
    /// veins with a direct column-biome lookup, steep cliff exposure, high-altitude snowline,
    /// striped badlands terracotta, and fast bit-hash deepslate/bedrock transitions.
    #[expect(clippy::too_many_lines)]
    fn build_surface_fast_overworld(
        &mut self,
        surface_biomes: &SurfaceBiomeNeighborhood,
        start_x: i32,
        start_z: i32,
        min_y: i8,
    ) {
        #[inline]
        const fn fast_pos_hash(x: i32, y: i32, z: i32) -> u32 {
            let h = (x as u32).wrapping_mul(374_761_393)
                ^ (y as u32).wrapping_mul(668_265_263)
                ^ (z as u32).wrapping_mul(2_147_483_647);
            let h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
            h ^ (h >> 16)
        }

        const TERRACOTTA_BANDS: [&Block; 8] = [
            &Block::TERRACOTTA,
            &Block::ORANGE_TERRACOTTA,
            &Block::TERRACOTTA,
            &Block::YELLOW_TERRACOTTA,
            &Block::BROWN_TERRACOTTA,
            &Block::RED_TERRACOTTA,
            &Block::LIGHT_GRAY_TERRACOTTA,
            &Block::WHITE_TERRACOTTA,
        ];

        let stone_id = Block::STONE.default_state.id;
        let grass_id = Block::GRASS_BLOCK.default_state.id;
        let dirt_id = Block::DIRT.default_state.id;
        let sand_id = Block::SAND.default_state.id;
        let sandstone_id = Block::SANDSTONE.default_state.id;
        let red_sand_id = Block::RED_SAND.default_state.id;
        let gravel_id = Block::GRAVEL.default_state.id;
        let snow_block_id = Block::SNOW_BLOCK.default_state.id;
        let mycelium_id = Block::MYCELIUM.default_state.id;
        let podzol_id = Block::PODZOL.default_state.id;
        let mud_id = Block::MUD.default_state.id;
        let deepslate_id = Block::DEEPSLATE.default_state.id;
        let bedrock_id = Block::BEDROCK.default_state.id;
        let water_id = Block::WATER.default_state.id;
        let lava_id = Block::LAVA.default_state.id;

        let min_y_i32 = i32::from(min_y);
        let chunk_height = i32::from(self.height());
        let max_world_y = min_y_i32 + chunk_height - 1;
        let map_len = self.flat_block_map.len();

        for local_x in 0..16i32 {
            for local_z in 0..16i32 {
                let x = start_x + local_x;
                let z = start_z + local_z;
                let top_block = self.top_block_height_exclusive(local_x, local_z);
                let max_y = top_block.min(max_world_y);
                if max_y < min_y_i32 {
                    continue;
                }

                let biome_id = self
                    .get_terrain_gen_biome_id_from_neighborhood(surface_biomes, x, max_y, z)
                    .unwrap_or(Biome::PLAINS.id);

                // Cheap in-chunk slope estimate for dramatic stone cliff faces on mountains.
                let hm_idx = Self::local_position_to_height_map_index(local_x, local_z);
                let h_here = self.flat_surface_height_map[hm_idx];
                let h_x = self.flat_surface_height_map
                    [Self::local_position_to_height_map_index((local_x + 1).min(15), local_z)];
                let h_z = self.flat_surface_height_map
                    [Self::local_position_to_height_map_index(local_x, (local_z + 1).min(15))];
                let is_steep = (h_here - h_x).abs() >= 4 || (h_here - h_z).abs() >= 4;

                let (mut top_id, under_id, underwater_id, deep_id, surface_depth, is_badlands) =
                    if biome_id == Biome::DESERT.id {
                        (sand_id, sand_id, sand_id, sandstone_id, 4u8, false)
                    } else if biome_id == Biome::BEACH.id || biome_id == Biome::SNOWY_BEACH.id {
                        (sand_id, sand_id, sand_id, sandstone_id, 3u8, false)
                    } else if biome_id == Biome::BADLANDS.id
                        || biome_id == Biome::ERODED_BADLANDS.id
                        || biome_id == Biome::WOODED_BADLANDS.id
                    {
                        (red_sand_id, red_sand_id, red_sand_id, stone_id, 8u8, true)
                    } else if biome_id == Biome::SNOWY_SLOPES.id
                        || biome_id == Biome::FROZEN_PEAKS.id
                        || biome_id == Biome::GROVE.id
                        || biome_id == Biome::ICE_SPIKES.id
                    {
                        (snow_block_id, dirt_id, gravel_id, stone_id, 3u8, false)
                    } else if biome_id == Biome::JAGGED_PEAKS.id
                        || biome_id == Biome::STONY_PEAKS.id
                        || biome_id == Biome::STONY_SHORE.id
                    {
                        (stone_id, stone_id, gravel_id, stone_id, 2u8, false)
                    } else if biome_id == Biome::WINDSWEPT_GRAVELLY_HILLS.id {
                        (gravel_id, stone_id, gravel_id, stone_id, 3u8, false)
                    } else if biome_id == Biome::MUSHROOM_FIELDS.id {
                        (mycelium_id, dirt_id, dirt_id, stone_id, 4u8, false)
                    } else if biome_id == Biome::OLD_GROWTH_PINE_TAIGA.id
                        || biome_id == Biome::OLD_GROWTH_SPRUCE_TAIGA.id
                    {
                        (podzol_id, dirt_id, gravel_id, stone_id, 4u8, false)
                    } else if biome_id == Biome::WARM_OCEAN.id
                        || biome_id == Biome::LUKEWARM_OCEAN.id
                        || biome_id == Biome::DEEP_LUKEWARM_OCEAN.id
                    {
                        (sand_id, sandstone_id, sand_id, sandstone_id, 3u8, false)
                    } else if biome_id == Biome::OCEAN.id
                        || biome_id == Biome::DEEP_OCEAN.id
                        || biome_id == Biome::COLD_OCEAN.id
                        || biome_id == Biome::DEEP_COLD_OCEAN.id
                        || biome_id == Biome::FROZEN_OCEAN.id
                        || biome_id == Biome::DEEP_FROZEN_OCEAN.id
                    {
                        (gravel_id, stone_id, gravel_id, stone_id, 3u8, false)
                    } else if biome_id == Biome::MANGROVE_SWAMP.id {
                        (mud_id, mud_id, mud_id, stone_id, 4u8, false)
                    } else if biome_id == Biome::RIVER.id || biome_id == Biome::FROZEN_RIVER.id {
                        (grass_id, dirt_id, sand_id, stone_id, 3u8, false)
                    } else {
                        (grass_id, dirt_id, gravel_id, stone_id, 4u8, false)
                    };

                // High mountain snow cap & steep cliff rock exposure.
                if !is_badlands {
                    if is_steep && max_y >= 80 && top_id != sand_id {
                        top_id = stone_id;
                    } else if max_y >= 124 && top_id != sand_id {
                        top_id = snow_block_id;
                    }
                }

                // 1. Top surface painting (stops immediately once `surface_depth` solid blocks painted).
                let mut submerged = false;
                let mut stone_depth = 0u8;
                for y in (min_y_i32..=max_y).rev() {
                    let local_y = y - min_y_i32;
                    let flat_idx = Self::local_pos_to_block_index(local_x, local_y, local_z);
                    if flat_idx >= map_len {
                        continue;
                    }
                    let state_id = self.flat_block_map[flat_idx];
                    if state_id == BlockStateId::AIR {
                        if stone_depth > 0 {
                            break;
                        }
                        submerged = false;
                        continue;
                    }
                    if state_id == water_id || state_id == lava_id {
                        submerged = true;
                        continue;
                    }
                    if state_id != stone_id {
                        stone_depth += 1;
                        if stone_depth >= surface_depth {
                            break;
                        }
                        continue;
                    }

                    stone_depth += 1;
                    let replacement = if is_badlands {
                        if stone_depth == 1 && y < 74 {
                            red_sand_id
                        } else {
                            let band_idx = ((y + ((x ^ z) & 3)).rem_euclid(8)) as usize;
                            TERRACOTTA_BANDS[band_idx].default_state.id
                        }
                    } else if stone_depth == 1 {
                        if submerged { underwater_id } else { top_id }
                    } else if stone_depth == surface_depth {
                        deep_id
                    } else {
                        under_id
                    };

                    if replacement != stone_id {
                        self.flat_block_map[flat_idx] = replacement;
                    }
                    if stone_depth >= surface_depth {
                        break;
                    }
                }

                // 2. Fast deepslate transition (y <= 7) and bedrock floor (min_y..min_y+5).
                let deep_top = max_y.min(7);
                if deep_top >= min_y_i32 {
                    for y in (min_y_i32..=deep_top).rev() {
                        let local_y = y - min_y_i32;
                        let flat_idx = Self::local_pos_to_block_index(local_x, local_y, local_z);
                        if flat_idx >= map_len {
                            continue;
                        }
                        let state_id = self.flat_block_map[flat_idx];
                        if y <= min_y_i32 + 4
                            && (y == min_y_i32
                                || (fast_pos_hash(x, y, z) % 5) < (min_y_i32 + 5 - y) as u32)
                        {
                            self.flat_block_map[flat_idx] = bedrock_id;
                            continue;
                        }
                        if state_id == stone_id
                            && (y <= 0 || (fast_pos_hash(x, y, z) & 7) < (8 - y) as u32)
                        {
                            self.flat_block_map[flat_idx] = deepslate_id;
                        }
                    }
                }
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    #[expect(
        clippy::panic,
        reason = "surface scheduling guarantees a complete 3x3 biome neighborhood"
    )]
    pub(crate) fn build_surface(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        surface_biomes: &SurfaceBiomeNeighborhood,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) {
        let start_x = chunk_pos::start_block_x(self.x);
        let start_z = chunk_pos::start_block_z(self.z);
        let min_y = self.bottom_y();

        let settings = generator.settings;
        if let Some(terrain) = &generator.continental {
            self.build_surface_continental(terrain, start_x, start_z, min_y);
            return;
        }
        // Phase 7 unchained: fast biome-LUT surface builder for Overworld (stone + sea_level 63),
        // skipping per-voxel CompiledSurfaceRule trees, Xoroshiro gradients, and noise ore veins.
        // Nether and End continue using CompiledSurfaceRule.
        if settings.default_block.id == Block::STONE.default_state.id && settings.sea_level == 63 {
            self.build_surface_fast_overworld(surface_biomes, start_x, start_z, min_y);
            return;
        }
        let random_config = &generator.random_config;
        let terrain_cache = &generator.terrain_cache;

        let random = &random_config.base_random_deriver;
        let mut context = MaterialRuleContext::new(
            self.generation_bottom_y(),
            self.generation_height(),
            random,
            random_config.legacy_random_source,
            random_config.seed,
            &terrain_cache.terrain_builder,
            &terrain_cache.surface_noise,
            &terrain_cache.secondary_noise,
            settings.sea_level,
        )
        .with_prebaked(
            &terrain_cache.noise_threshold_samplers,
            &terrain_cache.vertical_gradient_splitters,
            terrain_cache.legacy_root_seed,
        );
        context.surface_biomes = Some(surface_biomes);
        let mut vein_context = if settings.ore_veins_enabled {
            let chunk_min_y = i32::from(min_y);
            let chunk_max_y = chunk_min_y + i32::from(self.height());
            let vein_min_y = (-60).max(chunk_min_y);
            let vein_max_y = 52.min(chunk_max_y);
            let vein_height = (vein_max_y - vein_min_y).max(0) as usize;
            if vein_height == 0 {
                None
            } else {
                let volume = DensityVolume::with_block_step(
                    16,
                    vein_height,
                    16,
                    start_x,
                    vein_min_y,
                    start_z,
                );
                let mut router = ChunkVeinRouter::generate(&generator.base_router.vein);
                // Because trilinear interpolation stays within the convex hull of its
                // cell corners, check the coarse cell corners first; on ~85% of chunks
                // where |toggle| < 0.4 everywhere, skip all 28,672 interpolations.
                let (has_iron, has_copper) =
                    if let Some((cell_xz, cell_y)) = router.vein_toggle_cell_size() {
                        let min_cell_x = volume.min_block_x.div_euclid(cell_xz);
                        let min_cell_y = volume.min_block_y.div_euclid(cell_y);
                        let min_cell_z = volume.min_block_z.div_euclid(cell_xz);
                        let max_block_x = volume.max_block_x();
                        let max_block_y = volume.max_block_y();
                        let max_block_z = volume.max_block_z();
                        let count = |min_cell: i32, max_block: i32, cell: i32| {
                            let c = (max_block.div_euclid(cell) - min_cell + 1) as usize;
                            if max_block.rem_euclid(cell) == 0 {
                                c
                            } else {
                                c + 1
                            }
                        };
                        let coarse_vol = DensityVolume::new(
                            count(min_cell_x, max_block_x, cell_xz),
                            count(min_cell_y, max_block_y, cell_y),
                            count(min_cell_z, max_block_z, cell_xz),
                            min_cell_x * cell_xz,
                            min_cell_y * cell_y,
                            min_cell_z * cell_xz,
                            cell_xz,
                            cell_y,
                            cell_xz,
                        );
                        let mut coarse = DensityBuffer::acquire(&coarse_vol);
                        router.vein_toggle_volume(&mut coarse, &coarse_vol);
                        let mut iron = false;
                        let mut copper = false;
                        for &v in coarse.iter() {
                            if v <= -0.4 {
                                iron = true;
                            } else if v >= 0.4 {
                                copper = true;
                            }
                            if iron && copper {
                                break;
                            }
                        }
                        (iron, copper)
                    } else {
                        (true, true)
                    };
                (has_iron || has_copper).then(|| {
                    let mut vein_toggle = DensityBuffer::acquire(&volume);
                    router.vein_toggle_volume(&mut vein_toggle, &volume);
                    VeinContext {
                        volume,
                        vein_toggle,
                        vein_ridged: None,
                        router,
                        ore_random_deriver: &random_config.ore_random_deriver,
                        has_iron,
                        has_copper,
                    }
                })
            }
        } else {
            None
        };
        let has_iron_vein = vein_context.as_ref().is_some_and(|v| v.has_iron);
        let has_copper_vein = vein_context.as_ref().is_some_and(|v| v.has_copper);
        context.vein_context = vein_context.as_mut();
        let has_eroded_badlands = surface_biomes.contains_biome(Biome::ERODED_BADLANDS.id);
        let has_frozen_ocean = surface_biomes.contains_biome(Biome::FROZEN_OCEAN.id)
            || surface_biomes.contains_biome(Biome::DEEP_FROZEN_OCEAN.id);
        let check_column_biome = has_eroded_badlands || has_frozen_ocean;

        let min_y_i32 = i32::from(min_y);
        let chunk_height = i32::from(self.height());

        CompiledSurfaceRule::with_compiled(
            generator.surface_rule,
            surface_biomes,
            self.generation_bottom_y(),
            self.generation_height(),
            has_iron_vein,
            has_copper_vein,
            &terrain_cache.noise_threshold_samplers,
            &terrain_cache.vertical_gradient_splitters,
            |compiled_rule| {
                for local_x in 0..16 {
                    for local_z in 0..16 {
                        let x = start_x + local_x;
                        let z = start_z + local_z;

                        let top_block = self.top_block_height_exclusive(local_x, local_z);

                        let biome_y = if settings.legacy_random_source {
                            0
                        } else {
                            top_block
                        };

                        let this_biome = check_column_biome.then(|| {
                            let Some(id) = self.get_terrain_gen_biome_id_from_neighborhood(
                                surface_biomes,
                                x,
                                biome_y,
                                z,
                            ) else {
                                panic!("surface biome neighborhood must cover fuzzy biome lookup");
                            };
                            if id == Biome::ERODED_BADLANDS {
                                terrain_cache
                                    .terrain_builder
                                    .place_badlands_pillar(self, x, z, top_block);
                            }
                            id
                        });

                        let top_block = self.top_block_height_exclusive(local_x, local_z);
                        let hm_index = Self::local_position_to_height_map_index(local_x, local_z);

                        context.init_horizontal(x, z);
                        context.lazy_ceiling_min = Some(i32::MAX);

                        let max_y = top_block.min(min_y_i32 + chunk_height - 1);
                        let surface_min_y = if compiled_rule.uses_preliminary_surface() {
                            estimate_surface_height(&mut context, surface_height_estimate_sampler)
                        } else if compiled_rule.below_gradient_fast_path().is_some() {
                            max_y.saturating_add(1)
                        } else {
                            min_y_i32
                        };

                        let mut stone_depth_above = 0;
                        let mut fluid_height = i32::MIN;
                        let above_start = surface_min_y.max(min_y_i32);

                        // 1. Above preliminary surface (y >= surface_min_y): full specialized biome rules.
                        if max_y >= above_start {
                            for y in (above_start..=max_y).rev() {
                                let local_y = y - min_y_i32;
                                let flat_idx =
                                    Self::local_pos_to_block_index(local_x, local_y, local_z);
                                let state_id = self
                                    .flat_block_map
                                    .get(flat_idx)
                                    .copied()
                                    .unwrap_or(BlockStateId::AIR);
                                if state_id == BlockStateId::AIR {
                                    stone_depth_above = 0;
                                    fluid_height = i32::MIN;
                                    continue;
                                }
                                let state = state_id.to_state();
                                if state.is_air() {
                                    stone_depth_above = 0;
                                    fluid_height = i32::MIN;
                                    continue;
                                }
                                if state.is_liquid() {
                                    if fluid_height == i32::MIN {
                                        fluid_height = y + 1;
                                    }
                                    continue;
                                }

                                stone_depth_above += 1;
                                context.init_vertical(stone_depth_above, 0, y, fluid_height);

                                let new_state = compiled_rule.try_apply_above(
                                    self,
                                    &mut context,
                                    surface_height_estimate_sampler,
                                );

                                if let Some(new_state) = new_state
                                    && new_state.id != state_id
                                {
                                    let min_hm = self.flat_ocean_floor_height_map[hm_index].min(
                                        self.flat_motion_blocking_no_leaves_height_map[hm_index],
                                    );
                                    if (y as i16) < min_hm && flat_idx < self.flat_block_map.len() {
                                        self.flat_block_map[flat_idx] = new_state.id;
                                        if new_state.luminance != 0 {
                                            self.mark_emissive_section((local_y as usize) >> 4);
                                        }
                                    } else {
                                        self.set_block_state(x, y, z, new_state);
                                    }
                                }
                            }
                        }

                        // 2. Below preliminary surface (y < surface_min_y).
                        let below_top = max_y.min(surface_min_y.saturating_sub(1));
                        if below_top >= min_y_i32 {
                            if let Some((grad_rules, max_active_y)) =
                                compiled_rule.below_gradient_fast_path()
                            {
                                let scan_top = below_top.min(max_active_y);
                                let default_stone_id = self.default_block.id;
                                let min_hm = self.flat_ocean_floor_height_map[hm_index]
                                    .min(self.flat_motion_blocking_no_leaves_height_map[hm_index]);
                                let map_len = self.flat_block_map.len();
                                for y in (min_y_i32..=scan_top).rev() {
                                    let local_y = y - min_y_i32;
                                    let flat_idx =
                                        Self::local_pos_to_block_index(local_x, local_y, local_z);
                                    if flat_idx >= map_len {
                                        continue;
                                    }
                                    let state_id = self.flat_block_map[flat_idx];
                                    if state_id == BlockStateId::AIR {
                                        continue;
                                    }
                                    if state_id != default_stone_id {
                                        let state = state_id.to_state();
                                        if state.is_air() || state.is_liquid() {
                                            continue;
                                        }
                                    }

                                    context.block_pos_y = y;
                                    let mut chosen = None;
                                    for rule in grad_rules {
                                        if y <= rule.true_at {
                                            chosen = Some(rule.state);
                                            break;
                                        }
                                        if y < rule.false_at
                                            && test_vertical_gradient_resolved(
                                                rule.true_at,
                                                rule.false_at,
                                                rule.splitter_idx,
                                                rule.random_lo,
                                                rule.random_hi,
                                                &context,
                                            )
                                        {
                                            chosen = Some(rule.state);
                                            break;
                                        }
                                    }
                                    if let Some(new_state) = chosen
                                        && new_state.id != state_id
                                    {
                                        if (y as i16) < min_hm {
                                            self.flat_block_map[flat_idx] = new_state.id;
                                            if new_state.luminance != 0 {
                                                self.mark_emissive_section((local_y as usize) >> 4);
                                            }
                                        } else {
                                            self.set_block_state(x, y, z, new_state);
                                        }
                                    }
                                }
                            } else {
                                for y in (min_y_i32..=below_top).rev() {
                                    let local_y = y - min_y_i32;
                                    let flat_idx =
                                        Self::local_pos_to_block_index(local_x, local_y, local_z);
                                    let state_id = self
                                        .flat_block_map
                                        .get(flat_idx)
                                        .copied()
                                        .unwrap_or(BlockStateId::AIR);
                                    if state_id == BlockStateId::AIR {
                                        stone_depth_above = 0;
                                        fluid_height = i32::MIN;
                                        continue;
                                    }
                                    let state = state_id.to_state();
                                    if state.is_air() {
                                        stone_depth_above = 0;
                                        fluid_height = i32::MIN;
                                        continue;
                                    }
                                    if state.is_liquid() {
                                        if fluid_height == i32::MIN {
                                            fluid_height = y + 1;
                                        }
                                        continue;
                                    }

                                    stone_depth_above += 1;
                                    context.init_vertical(stone_depth_above, 0, y, fluid_height);

                                    let new_state = compiled_rule.try_apply_below(
                                        self,
                                        &mut context,
                                        surface_height_estimate_sampler,
                                    );

                                    if let Some(new_state) = new_state
                                        && new_state.id != state_id
                                    {
                                        let min_hm = self.flat_ocean_floor_height_map[hm_index]
                                            .min(
                                                self.flat_motion_blocking_no_leaves_height_map
                                                    [hm_index],
                                            );
                                        if (y as i16) < min_hm
                                            && flat_idx < self.flat_block_map.len()
                                        {
                                            self.flat_block_map[flat_idx] = new_state.id;
                                            if new_state.luminance != 0 {
                                                self.mark_emissive_section((local_y as usize) >> 4);
                                            }
                                        } else {
                                            self.set_block_state(x, y, z, new_state);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(this_biome) = this_biome
                            && (this_biome == Biome::FROZEN_OCEAN
                                || this_biome == Biome::DEEP_FROZEN_OCEAN)
                        {
                            let surface_estimate = estimate_surface_height(
                                &mut context,
                                surface_height_estimate_sampler,
                            );

                            terrain_cache.terrain_builder.place_iceberg(
                                self,
                                Biome::from_id(this_biome).unwrap_or(&Biome::PLAINS),
                                x,
                                z,
                                surface_estimate,
                                top_block,
                                settings.sea_level,
                                &random_config.base_random_deriver,
                            );
                        }
                    }
                }
            },
        );
    }

    pub fn generate_features_and_structure<T: GenerationCache>(
        cache: &mut T,
        block_registry: &dyn WorldPortalExt,
        random_config: &GlobalRandomConfig,
    ) {
        let (center_x, center_z, min_y, generation_min_y, generation_height) = {
            let chunk = cache.get_center_chunk();
            (
                chunk.x,
                chunk.z,
                chunk.bottom_y() as i32,
                chunk.generation_bottom_y(),
                chunk.generation_height(),
            )
        };

        // Vanilla gathers every biome stored in the 3x3 chunk neighborhood before selecting the
        // globally ordered feature set.
        let mut possible_biome_bits = [0u64; 4];
        for chunk_x in center_x - 1..=center_x + 1 {
            for chunk_z in center_z - 1..=center_z + 1 {
                if let Some(chunk) = cache.get_chunk(chunk_x, chunk_z) {
                    for &biome_id in &chunk.flat_biome_map {
                        possible_biome_bits[(biome_id >> 6) as usize] |= 1u64 << (biome_id & 63);
                    }
                }
            }
        }

        let start_block_x = chunk_pos::start_block_x(center_x);
        let start_block_z = chunk_pos::start_block_z(center_z);
        let origin_pos = BlockPos::new(start_block_x, min_y, start_block_z);

        let population_seed =
            WorldgenRandom::get_population_seed(random_config.seed, start_block_x, start_block_z);

        for chunk_x in center_x - 1..=center_x + 1 {
            for chunk_z in center_z - 1..=center_z + 1 {
                if let Some(chunk) = cache.get_chunk_mut(chunk_x, chunk_z)
                    && chunk.flat_surface_wg_height_map[0] == i16::MIN
                {
                    chunk.prime_heightmaps();
                    chunk.snapshot_wg_heightmaps();
                }
            }
        }

        let active_structures = Self::collect_active_structures(cache, center_x, center_z);

        for step in 0..11 {
            if !active_structures.is_empty() {
                Self::generate_structure_step(
                    cache,
                    block_registry,
                    step,
                    population_seed,
                    random_config.seed as i64,
                    &active_structures,
                );
            }

            for_each_selected_feature(&possible_biome_bits, step, |global_index, feature_enum| {
                if let Some(feature) = PLACED_FEATURES.get(&feature_enum) {
                    let decorator_seed =
                        get_decorator_seed(population_seed, global_index as u64, step as u64);
                    let mut random =
                        RandomGenerator::Worldgen(WorldgenRandom::from_seed(decorator_seed));

                    feature.generate(
                        cache,
                        block_registry,
                        generation_min_y,
                        generation_height,
                        feature_enum,
                        &mut random,
                        origin_pos,
                    );
                }
            });
        }

        cache.get_center_chunk_mut().stage = StagedChunkEnum::Features;
    }

    fn collect_active_structures<T: GenerationCache>(
        cache: &T,
        center_x: i32,
        center_z: i32,
    ) -> Vec<(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)> {
        let mut active: Vec<(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)> = Vec::new();
        let mut push_unique =
            |key: StructureKeys, collector: &Arc<Mutex<StructurePiecesCollector>>| {
                if !active
                    .iter()
                    .any(|(k, c)| *k == key && Arc::ptr_eq(c, collector))
                {
                    active.push((key, collector.clone()));
                }
            };

        let center_chunk = cache.get_center_chunk();
        for (&id, instance) in &center_chunk.structure_starts {
            match instance {
                StructureInstance::Start(pos) => push_unique(id, &pos.collector),
                StructureInstance::Reference(collector) => push_unique(id, collector),
            }
        }
        for (id, collector_arc) in &center_chunk.structure_references {
            push_unique(*id, collector_arc);
        }

        let start_x = chunk_pos::start_block_x(center_x);
        let start_z = chunk_pos::start_block_z(center_z);
        let end_x = start_x + 15;
        let end_z = start_z + 15;

        let radius = 8;
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx == 0 && dz == 0 {
                    continue;
                }
                if let Some(neighbor) = cache.try_get_proto_chunk(center_x + dx, center_z + dz) {
                    for (&id, instance) in &neighbor.structure_starts {
                        if let StructureInstance::Start(pos) = instance
                            && pos
                                .get_bounding_box()
                                .intersects_raw_xz(start_x, start_z, end_x, end_z)
                        {
                            push_unique(id, &pos.collector);
                        }
                    }
                }
            }
        }

        active
    }

    fn generate_structure_step<T: GenerationCache>(
        cache: &mut T,
        block_registry: &dyn WorldPortalExt,
        step: usize,
        population_seed: u64,
        world_seed: i64,
        active_structures: &[(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)],
    ) {
        static STRUCTURES_PER_STEP: LazyLock<[Vec<StructureKeys>; 11]> = LazyLock::new(|| {
            let mut steps: [Vec<StructureKeys>; 11] = Default::default();
            for name in StructureKeys::all_names() {
                if let Some(key) = StructureKeys::from_name(name) {
                    let s = Structure::get(&key);
                    steps[s.step.ordinal()].push(key);
                }
            }
            steps
        });

        let structures = &STRUCTURES_PER_STEP[step];
        for (index, &structure_key) in structures.iter().enumerate() {
            if !active_structures.iter().any(|(k, _)| *k == structure_key) {
                continue;
            }

            let decorator_seed = get_decorator_seed(population_seed, index as u64, step as u64);
            let mut random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(decorator_seed));

            let chunk = cache.get_center_chunk_mut();
            for (k, collector_arc) in active_structures {
                if *k == structure_key {
                    let mut collector = collector_arc
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    collector.generate_in_chunk(chunk, block_registry, &mut random, world_seed);
                }
            }
        }
    }

    /// Returns every biome allowed by at least one structure in the set.
    #[must_use]
    pub fn get_allowed_biomes(set: &StructureSet) -> Vec<u16> {
        let mut allowed_biomes = Vec::new();
        for entry in set.structures {
            allowed_biomes.extend_from_slice(Self::structure_biomes(entry.structure));
        }
        allowed_biomes
    }

    /// The biomes a structure may start in (vanilla `Structure.biomes()`).
    #[must_use]
    pub fn structure_biomes(key: StructureKeys) -> &'static [u16] {
        let structure = Structure::get(&key);
        get_tag_ids(
            RegistryKey::WorldgenBiome,
            structure
                .biomes
                .strip_prefix('#')
                .unwrap_or(structure.biomes),
        )
        .unwrap_or_default()
    }

    /// Returns the deterministic weighted fallback order for structures in a set.
    pub(crate) fn weighted_structure_order(
        entries: &[WeightedEntry],
        seed: u64,
        chunk_x: i32,
        chunk_z: i32,
    ) -> Vec<WeightedEntry> {
        let mut candidates = entries.to_vec();
        let large_feature_seed = get_large_feature_seed(seed, chunk_x, chunk_z);
        let mut random = LegacyRand::from_seed(large_feature_seed);
        let mut total_weight: u32 = candidates.iter().map(|entry| entry.weight).sum();
        let mut ordered = Vec::with_capacity(candidates.len());

        while !candidates.is_empty() {
            let mut roll = random.next_bounded_i32(total_weight as i32);
            let mut selected_idx = 0;

            for (index, entry) in candidates.iter().enumerate() {
                roll -= entry.weight as i32;
                if roll < 0 {
                    selected_idx = index;
                    break;
                }
            }

            let selected = candidates.remove(selected_idx);
            total_weight -= selected.weight;
            ordered.push(selected);
        }

        ordered
    }

    /// Creates the structure starts owned by this chunk.
    pub fn set_structure_starts(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Biomes);
        let random_config = &generator.random_config;
        let settings = generator.settings;
        let global_cache = &generator.global_structure_cache;
        let calculator = &generator.structure_calculator;

        let seed = random_config.seed;

        let mut height_sampler: Option<
            crate::generation::structure::height_sampler::NoiseHeightSampler,
        > = None;
        let mut multi_noise_sampler: Option<MultiNoiseSampler<'_>> = None;

        for (i, set) in StructureSet::ALL.iter().enumerate() {
            if !generator.enabled_structure_sets.contains(&i) {
                continue;
            }

            if !should_generate_structure(&set.placement, calculator, self.x, self.z, global_cache)
            {
                continue;
            }

            if set.structures.len() == 1 {
                if let Some(entry) = set.structures.first() {
                    self.try_set_structure_start(
                        global_cache,
                        settings.sea_level,
                        entry,
                        generator,
                        &mut height_sampler,
                        &mut multi_noise_sampler,
                    );
                }
                continue;
            }

            for entry in Self::weighted_structure_order(set.structures, seed, self.x, self.z) {
                if self.try_set_structure_start(
                    global_cache,
                    settings.sea_level,
                    &entry,
                    generator,
                    &mut height_sampler,
                    &mut multi_noise_sampler,
                ) {
                    break;
                }
            }
        }
        self.stage = StagedChunkEnum::StructureStart;
    }

    /// Attempts to create and store the selected structure start in this chunk.
    fn try_set_structure_start<'a>(
        &mut self,
        global_cache: &GlobalStructureCache,
        sea_level: i32,
        entry: &WeightedEntry,
        generator: &'a super::generator::VanillaGenerator,
        height_sampler: &mut Option<
            crate::generation::structure::height_sampler::NoiseHeightSampler<'a>,
        >,
        multi_noise_sampler: &mut Option<MultiNoiseSampler<'a>>,
    ) -> bool {
        let chunk_x = self.x;
        let chunk_z = self.z;
        let min_y = (self.generation_bottom_y() as i32).max(self.bottom_y() as i32);
        let height = self.generation_height().min(self.height());
        let position =
            global_cache.get_or_compute_structure_start(entry.structure, chunk_x, chunk_z, || {
                let hs = height_sampler.get_or_insert_with(|| {
                    crate::generation::structure::height_sampler::NoiseHeightSampler::new(generator)
                });
                let mns = multi_noise_sampler.get_or_insert_with(|| {
                    MultiNoiseSampler::generate(&generator.base_router.multi_noise)
                });
                let structure = Structure::get(&entry.structure);
                let context = StructureGeneratorContext {
                    seed: generator.random_config.seed as i64,
                    chunk_x,
                    chunk_z,
                    random: create_chunk_random(
                        generator.random_config.seed as i64,
                        chunk_x,
                        chunk_z,
                    ),
                    sea_level,
                    min_y,
                    height,
                    height_sampler: Some(hs),
                    structure_key: Some(entry.structure),
                };
                lazily_generate_structure(
                    &entry.structure,
                    structure,
                    context,
                    &generator.biome_supplier,
                    mns,
                    generator.continental.as_ref(),
                )
            });

        if let Some(pos) = position {
            self.structure_starts
                .insert(entry.structure, StructureInstance::Start(pos));
            return true;
        }
        false
    }

    /// Every `wanted` structure start, from this chunk or up to 8 chunks away, that reaches
    /// into the chunk at `chunk_x`, `chunk_z`.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn structure_references_in_chunk(
        generator: &super::generator::VanillaGenerator,
        chunk_x: i32,
        chunk_z: i32,
        chunk_min_y: i32,
        chunk_height: u16,
        wanted: impl Fn(StructureKeys) -> bool,
    ) -> Vec<(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)> {
        let random_config = &generator.random_config;
        let settings = generator.settings;
        let noise_router = &generator.base_router;
        let global_cache = &generator.global_structure_cache;
        let calculator = &generator.structure_calculator;

        let start_x = chunk_pos::start_block_x(chunk_x);
        let start_z = chunk_pos::start_block_z(chunk_z);
        let end_x = start_x + 15;
        let end_z = start_z + 15;

        let seed = random_config.seed as i64;

        let base_supplier: &dyn BiomeSupplier = &generator.biome_supplier;
        let blender = Blender::empty();
        let biome_supplier = blender.get_biome_supplier(base_supplier);
        let mut multi_noise_sampler = None;
        let mut height_sampler = None;

        let mut references = Vec::new();
        let mut candidate_chunks = Vec::with_capacity(4);

        for (set_index, set) in StructureSet::ALL.iter().enumerate() {
            if !generator.enabled_structure_sets.contains(&set_index)
                || !set.structures.iter().any(|entry| wanted(entry.structure))
            {
                continue;
            }

            candidate_chunks.clear();

            match &set.placement.placement_type {
                StructurePlacementType::RandomSpread(spread) => {
                    let min_rx = pumpkin_util::math::floor_div(chunk_x - 8, spread.spacing);
                    let max_rx = pumpkin_util::math::floor_div(chunk_x + 8, spread.spacing);
                    let min_rz = pumpkin_util::math::floor_div(chunk_z - 8, spread.spacing);
                    let max_rz = pumpkin_util::math::floor_div(chunk_z + 8, spread.spacing);

                    for rx in min_rx..=max_rx {
                        for rz in min_rz..=max_rz {
                            let (cx, cz) =
                                crate::generation::structure::placement::get_structure_chunk_in_region(
                                    spread,
                                    seed,
                                    rx,
                                    rz,
                                    set.placement.salt,
                                );
                            if (cx - chunk_x).abs() <= 8 && (cz - chunk_z).abs() <= 8 {
                                candidate_chunks.push((cx, cz));
                            }
                        }
                    }
                }
                StructurePlacementType::ConcentricRings(placement) => {
                    global_cache.collect_strongholds_in_range(
                        seed,
                        placement,
                        chunk_x,
                        chunk_z,
                        8,
                        &mut candidate_chunks,
                    );
                }
            }

            for &(candidate_chunk_x, candidate_chunk_z) in &candidate_chunks {
                if !should_generate_structure(
                    &set.placement,
                    calculator,
                    candidate_chunk_x,
                    candidate_chunk_z,
                    global_cache,
                ) {
                    continue;
                }

                let entries: std::borrow::Cow<'_, [WeightedEntry]> = if set.structures.len() == 1 {
                    std::borrow::Cow::Borrowed(set.structures)
                } else {
                    std::borrow::Cow::Owned(Self::weighted_structure_order(
                        set.structures,
                        random_config.seed,
                        candidate_chunk_x,
                        candidate_chunk_z,
                    ))
                };

                for entry in entries.iter() {
                    let structure = Structure::get(&entry.structure);

                    // A structure's placement depends only on its start chunk and the
                    // world seed, so cache it: otherwise every surrounding chunk whose
                    // references overlap it would re-run the (expensive) jigsaw
                    // expansion. `context` is only built on a cache miss.
                    let start_data = global_cache.get_or_compute_structure_start(
                        entry.structure,
                        candidate_chunk_x,
                        candidate_chunk_z,
                        || {
                            let hs = height_sampler.get_or_insert_with(|| {
                                crate::generation::structure::height_sampler::NoiseHeightSampler::new(
                                    generator,
                                )
                            });
                            let mns = multi_noise_sampler.get_or_insert_with(|| {
                                MultiNoiseSampler::generate(&noise_router.multi_noise)
                            });
                            let context = StructureGeneratorContext {
                                seed,
                                chunk_x: candidate_chunk_x,
                                chunk_z: candidate_chunk_z,
                                random: create_chunk_random(
                                    seed,
                                    candidate_chunk_x,
                                    candidate_chunk_z,
                                ),
                                sea_level: settings.sea_level,
                                min_y: chunk_min_y,
                                height: chunk_height,
                                height_sampler: Some(hs),
                                structure_key: Some(entry.structure),
                            };
                            lazily_generate_structure(
                                &entry.structure,
                                structure,
                                context,
                                &biome_supplier,
                                mns,
                                generator.continental.as_ref(),
                            )
                        },
                    );

                    if let Some(start_data) = start_data {
                        if wanted(entry.structure)
                            && start_data
                                .get_adjusted_bounding_box(&entry.structure)
                                .intersects_raw_xz(start_x, start_z, end_x, end_z)
                        {
                            references.push((entry.structure, start_data.collector));
                        }
                        break;
                    }
                }
            }
        }

        references
    }

    /// Adds references to nearby structure starts that intersect this chunk.
    pub fn set_structure_references(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::StructureStart);
        // Matches vanilla WorldGenerationContext:
        // minY = Math.max(heightAccessor.getMinY(), generator.getMinY())
        // height = Math.min(heightAccessor.getHeight(), generator.getGenDepth())
        let chunk_min_y = (self.generation_bottom_y() as i32).max(self.bottom_y() as i32);
        let chunk_height = self.generation_height().min(self.height());
        let references = Self::structure_references_in_chunk(
            generator,
            self.x,
            self.z,
            chunk_min_y,
            chunk_height,
            |_| true,
        );

        for (key, pos) in references {
            self.structure_starts
                .entry(key)
                .or_insert_with(|| StructureInstance::Reference(pos.clone()));
            self.structure_references.push((key, pos));
        }

        self.stage = StagedChunkEnum::StructureReferences;
    }

    const fn start_cell_x(&self, horizontal_cell_block_count: i32) -> i32 {
        self.start_block_x() / horizontal_cell_block_count
    }

    const fn start_cell_z(&self, horizontal_cell_block_count: i32) -> i32 {
        self.start_block_z() / horizontal_cell_block_count
    }

    const fn start_block_x(&self) -> i32 {
        start_block_x(self.x)
    }

    const fn start_block_z(&self) -> i32 {
        start_block_z(self.z)
    }
}

impl ProtoChunk {
    fn light_at(&self, sections: &[LightContainer], pos: &BlockPos) -> u8 {
        if pos.0.x >> 4 != self.x || pos.0.z >> 4 != self.z || pos.0.y < self.bottom_y() as i32 {
            return 0;
        }
        let section = ((pos.0.y - self.bottom_y() as i32) >> 4) as usize;
        sections.get(section).map_or(0, |light| {
            light.get(
                (pos.0.x & 15) as usize,
                (pos.0.y & 15) as usize,
                (pos.0.z & 15) as usize,
            )
        })
    }
}

impl BlockAccessor for ProtoChunk {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state(&position.0).to_block()
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        self.get_block_state(&position.0).to_state()
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state(&position.0)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        let id = self.get_block_state(&position.0);
        BlockState::from_id_with_block(id)
    }
}

impl BlockPlacer for ProtoChunk {
    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        self.get_block_state(pos)
    }

    fn set_block_state(&mut self, pos: &Vector3<i32>, state: &BlockState) {
        Self::set_block_state(self, pos.x, pos.y, pos.z, state);
    }

    fn add_block_entity(&mut self, nbt: NbtCompound) {
        self.add_block_entity(nbt);
    }

    fn get_height(&self, heightmap: HeightMap, x: i32, z: i32) -> Option<i32> {
        Some(self.get_top_y(&heightmap, x, z))
    }
}

impl GenerationCache for ProtoChunk {
    fn get_center_chunk_mut(&mut self) -> &mut ProtoChunk {
        self
    }
    fn get_center_chunk(&self) -> &ProtoChunk {
        self
    }
    fn get_chunk_mut(&mut self, cx: i32, cz: i32) -> Option<&mut ProtoChunk> {
        (cx == self.x && cz == self.z).then_some(self)
    }
    fn get_chunk(&self, cx: i32, cz: i32) -> Option<&ProtoChunk> {
        (cx == self.x && cz == self.z).then_some(self)
    }
    fn try_get_proto_chunk(&self, cx: i32, cz: i32) -> Option<&ProtoChunk> {
        self.get_chunk(cx, cz)
    }
    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        Self::get_block_state(self, pos)
    }
    fn get_fluid_and_fluid_state(&self, pos: &Vector3<i32>) -> (&'static Fluid, FluidState) {
        Fluid::fluid_state_of(GenerationCache::get_block_state(self, pos))
    }
    fn set_block_state(&mut self, pos: &Vector3<i32>, block_state: &BlockState) {
        Self::set_block_state(self, pos.x, pos.y, pos.z, block_state);
    }
    fn add_block_entity(&mut self, _pos: &Vector3<i32>, nbt: NbtCompound) {
        self.add_block_entity(nbt);
    }
    fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_motion_blocking_block_height_exclusive(self, x, z)
    }
    fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_motion_blocking_block_no_leaves_height_exclusive(self, x, z)
    }
    fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32 {
        Self::get_top_y(self, heightmap, x, z)
    }
    fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_block_height_exclusive(self, x, z)
    }
    fn top_block_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_block_wg_height_exclusive(self, x, z)
    }
    fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::ocean_floor_height_exclusive(self, x, z)
    }
    fn ocean_floor_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::ocean_floor_wg_height_exclusive(self, x, z)
    }
    fn is_air(&self, local_pos: &Vector3<i32>) -> bool {
        self.is_air(local_pos)
    }
    fn get_sky_light_level(&self, pos: &BlockPos) -> u8 {
        self.light_at(&self.light.sky_light, pos)
    }
    fn get_block_light_level(&self, pos: &BlockPos) -> u8 {
        self.light_at(&self.light.block_light, pos)
    }
    fn get_biome_for_terrain_gen(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        let biome_pos = self.get_terrain_gen_biome_pos(x, y, z);
        Self::get_biome(self, biome_pos.x, biome_pos.y, biome_pos.z)
    }
    fn get_blending_data(
        &self,
        _cx: i32,
        _cz: i32,
    ) -> Option<&crate::generation::blender::blending_data::BlendingData> {
        None
    }
    fn get_sea_level(&self) -> i32 {
        Self::get_sea_level(self)
    }
}

fn structure_entity_position(nbt: &NbtCompound) -> Option<(i32, i32, i32)> {
    let pos = nbt.get_list("Pos")?;
    let coordinate = |index: usize| {
        pos.get(index)?
            .extract_double()
            .map(|value| value.floor() as i32)
    };
    Some((coordinate(0)?, coordinate(1)?, coordinate(2)?))
}
