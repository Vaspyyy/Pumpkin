use pumpkin_data::{Block, BlockId, BlockState, block_properties::blocks_movement};
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;

use crate::generation::{
    generator::VanillaGenerator,
    noise::{
        aquifer_sampler::{
            AquiferSampler, AquiferSamplerImpl, FluidLevel, SeaLevelAquiferSampler,
            WorldAquiferSampler,
        },
        router::{
            chunk_density_function::ChunkNoiseFunctionBuilderOptions,
            chunk_noise_router::ChunkNoiseRouter,
            density_volume::{DensityBuffer, DensityVolume},
            surface_height_sampler::{
                SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
            },
        },
    },
    proto_chunk::StandardChunkFluidLevelSampler,
    section_coords,
};

use super::structures::HeightSampler;

pub struct NoiseHeightSampler<'a> {
    generator: &'a VanillaGenerator,
    router: Option<ChunkNoiseRouter<'a>>,
    preliminary: SurfaceHeightEstimateSampler<'a>,
    aquifers: FxHashMap<(i32, i32), AquiferSampler>,
    heights: FxHashMap<(i32, i32), i32>,
    ocean_floor_heights: FxHashMap<(i32, i32), i32>,
    columns: FxHashMap<(i32, i32), (i32, Vec<&'static BlockState>)>,
}

impl<'a> NoiseHeightSampler<'a> {
    pub fn new(generator: &'a VanillaGenerator) -> Self {
        let shape = &generator.settings.shape;
        let preliminary = SurfaceHeightEstimateSampler::generate_shared(
            &generator.base_router.surface_estimator,
            &SurfaceHeightSamplerBuilderOptions::new(
                i32::from(shape.min_y),
                i32::from(shape.max_y()),
                shape.vertical_cell_block_count() as usize,
            ),
            &generator.surface_height_cache,
        );
        Self {
            generator,
            router: None,
            preliminary,
            aquifers: FxHashMap::default(),
            heights: FxHashMap::default(),
            ocean_floor_heights: FxHashMap::default(),
            columns: FxHashMap::default(),
        }
    }

    fn make_aquifer(&self, chunk_x: i32, chunk_z: i32) -> AquiferSampler {
        let settings = self.generator.settings;
        let shape = &settings.shape;
        let fluid_sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );
        if settings.aquifers_enabled {
            AquiferSampler::Aquifer(Box::new(WorldAquiferSampler::new(
                chunk_x,
                chunk_z,
                &self.generator.random_config.aquifer_random_deriver,
                shape.min_y,
                shape.height,
                fluid_sampler,
            )))
        } else {
            AquiferSampler::SeaLevel(SeaLevelAquiferSampler::new(fluid_sampler))
        }
    }

    fn sample_column_densities(&mut self, x: i32, z: i32) -> (i32, DensityBuffer) {
        let shape = &self.generator.settings.shape;
        let min_y = i32::from(shape.min_y);
        let volume = DensityVolume::with_block_step(1, usize::from(shape.height), 1, x, min_y, z);
        let base_router = &self.generator.base_router.noise;
        let router = self.router.get_or_insert_with(|| {
            let options = ChunkNoiseFunctionBuilderOptions::new(Vec::new(), Vec::new(), None);
            ChunkNoiseRouter::generate_without_veins(base_router, &options)
        });
        let mut density = DensityBuffer::acquire(&volume);
        router.final_density_volume(&mut density, &volume);
        (min_y, density)
    }

    fn ensure_aquifer_for_chunk(&mut self, chunk_x: i32, chunk_z: i32) {
        let key = (chunk_x, chunk_z);
        if !self.aquifers.contains_key(&key) {
            let aquifer = self.make_aquifer(chunk_x, chunk_z);
            self.aquifers.insert(key, aquifer);
        }
    }

    fn ensure_column_sampled(&mut self, x: i32, z: i32) {
        if self.columns.contains_key(&(x, z)) {
            return;
        }

        let (min_y, densities) = self.sample_column_densities(x, z);
        let chunk_x = section_coords::block_to_section(x);
        let chunk_z = section_coords::block_to_section(z);
        self.ensure_aquifer_for_chunk(chunk_x, chunk_z);

        let default_block = self.generator.default_block;
        let Some(router) = self.router.as_mut() else {
            return;
        };
        let Some(aquifer) = self.aquifers.get_mut(&(chunk_x, chunk_z)) else {
            return;
        };
        let air_skip_above_y = match aquifer {
            AquiferSampler::Aquifer(world_aq) => {
                let (skip_y, air_above_y) =
                    world_aq.ensure_skip_sampling_above_y(&mut self.preliminary);
                Some(skip_y.max(air_above_y.saturating_sub(1)))
            }
            AquiferSampler::SeaLevel(_) => None,
        };

        let mut blocks = Vec::with_capacity(densities.len());
        for (idx, &density) in densities.iter().enumerate() {
            let block_y = min_y + idx as i32;
            let state = if density > 0.0 {
                default_block
            } else if let Some(skip_y) = air_skip_above_y
                && block_y > skip_y
            {
                Block::AIR.default_state
            } else {
                aquifer
                    .apply(
                        router,
                        &Vector3::new(x, block_y, z),
                        density,
                        &mut self.preliminary,
                    )
                    .0
                    .unwrap_or(default_block)
            };
            blocks.push(state);
        }
        self.columns.insert((x, z), (min_y, blocks));
    }

    fn scan_heights_top_down(
        &mut self,
        x: i32,
        z: i32,
        need_ocean_floor: bool,
    ) -> (i32, Option<i32>) {
        let (min_y, densities) = self.sample_column_densities(x, z);
        let chunk_x = section_coords::block_to_section(x);
        let chunk_z = section_coords::block_to_section(z);
        self.ensure_aquifer_for_chunk(chunk_x, chunk_z);

        let default_block = self.generator.default_block;
        let default_not_air = !default_block.is_air();
        let default_bm = default_not_air
            && blocks_movement(default_block, BlockId::from_state_id(default_block.id));

        let Some(router) = self.router.as_mut() else {
            return (min_y, Some(min_y - 1));
        };
        let Some(aquifer) = self.aquifers.get_mut(&(chunk_x, chunk_z)) else {
            return (min_y, Some(min_y - 1));
        };
        let air_skip_above_y = match aquifer {
            AquiferSampler::Aquifer(world_aq) => {
                let (skip_y, air_above_y) =
                    world_aq.ensure_skip_sampling_above_y(&mut self.preliminary);
                Some(skip_y.max(air_above_y.saturating_sub(1)))
            }
            AquiferSampler::SeaLevel(_) => None,
        };

        let mut surface_height: Option<i32> = None;
        let mut ocean_height: Option<i32> = None;

        for idx in (0..densities.len()).rev() {
            let block_y = min_y + idx as i32;
            let density = densities[idx];
            let (not_air, bm) = if density > 0.0 {
                (default_not_air, default_bm)
            } else if let Some(skip_y) = air_skip_above_y
                && block_y > skip_y
            {
                continue;
            } else {
                let state = aquifer
                    .apply(
                        router,
                        &Vector3::new(x, block_y, z),
                        density,
                        &mut self.preliminary,
                    )
                    .0
                    .unwrap_or(default_block);
                if state.id == default_block.id {
                    (default_not_air, default_bm)
                } else if state.is_air() {
                    continue;
                } else {
                    (
                        true,
                        blocks_movement(state, BlockId::from_state_id(state.id)),
                    )
                }
            };

            if surface_height.is_none() && not_air {
                surface_height = Some(block_y + 1);
            }
            if ocean_height.is_none() && bm {
                ocean_height = Some(block_y);
            }
            if surface_height.is_some() && (!need_ocean_floor || ocean_height.is_some()) {
                break;
            }
        }

        let surface = surface_height.unwrap_or(min_y);
        let ocean = if need_ocean_floor {
            Some(ocean_height.unwrap_or(min_y - 1))
        } else {
            ocean_height
        };
        (surface, ocean)
    }
}

impl HeightSampler for NoiseHeightSampler<'_> {
    fn estimate_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        if let Some(terrain) = &self.generator.continental {
            return terrain
                .surface_height(block_x, block_z)
                .max(crate::generation::continental::SEA_LEVEL)
                + 1;
        }
        let key = (block_x, block_z);
        if let Some(&height) = self.heights.get(&key) {
            return height;
        }
        if let Some((min_y, blocks)) = self.columns.get(&key) {
            let min_y = *min_y;
            let mut height = min_y;
            for (idx, &state) in blocks.iter().enumerate().rev() {
                if !state.is_air() {
                    height = min_y + idx as i32 + 1;
                    break;
                }
            }
            self.heights.insert(key, height);
            return height;
        }
        let (surface, ocean) = self.scan_heights_top_down(block_x, block_z, false);
        self.heights.insert(key, surface);
        if let Some(ocean_y) = ocean {
            self.ocean_floor_heights.insert(key, ocean_y);
        }
        surface
    }

    fn estimate_ocean_floor_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        if let Some(terrain) = &self.generator.continental {
            return terrain.surface_height(block_x, block_z) + 1;
        }
        let key = (block_x, block_z);
        if let Some(&height) = self.ocean_floor_heights.get(&key) {
            return height;
        }
        if let Some((min_y, blocks)) = self.columns.get(&key) {
            let min_y = *min_y;
            let mut height = min_y;
            for (idx, &state) in blocks.iter().enumerate().rev() {
                if blocks_movement(state, BlockId::from_state_id(state.id)) {
                    height = min_y + idx as i32 + 1;
                    break;
                }
            }
            let occupied = height - 1;
            self.ocean_floor_heights.insert(key, occupied);
            return occupied;
        }
        let (surface, ocean) = self.scan_heights_top_down(block_x, block_z, true);
        self.heights.entry(key).or_insert(surface);
        let occupied = ocean.unwrap_or(i32::from(self.generator.settings.shape.min_y) - 1);
        self.ocean_floor_heights.insert(key, occupied);
        occupied
    }

    fn sample_column_block(
        &mut self,
        block_x: i32,
        block_z: i32,
        y: i32,
    ) -> Option<&'static BlockState> {
        self.ensure_column_sampled(block_x, block_z);
        let (min_y, blocks) = self.columns.get(&(block_x, block_z))?;
        let idx = y - *min_y;
        if idx >= 0 && (idx as usize) < blocks.len() {
            Some(blocks[idx as usize])
        } else {
            Some(Block::AIR.default_state)
        }
    }
}
