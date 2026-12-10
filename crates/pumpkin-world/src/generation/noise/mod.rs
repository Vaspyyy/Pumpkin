pub mod aquifer_sampler;
pub mod ore_sampler;
pub mod perlin;
pub mod router;

use pumpkin_data::{Block, BlockState, noise_settings::GenerationShapeConfig};
use pumpkin_util::{math::vector3::Vector3, random::xoroshiro128::XoroshiroSplitter};

use crate::generation::{
    noise::{
        aquifer_sampler::{
            AquiferSampler, AquiferSamplerImpl, SeaLevelAquiferSampler, WorldAquiferSampler,
        },
        ore_sampler::OreVeinSampler,
    },
    proto_chunk::StandardChunkFluidLevelSampler,
    section_coords,
};

use super::{
    GlobalRandomConfig,
    noise::router::{
        chunk_density_function::ChunkNoiseFunctionBuilderOptions,
        chunk_noise_router::ChunkNoiseRouter,
        density_volume::{DensityBuffer, DensityVolume},
        proto_noise_router::ProtoNoiseRouter,
        surface_height_sampler::SurfaceHeightEstimateSampler,
    },
};

pub const LAVA_BLOCK: Block = Block::LAVA;
pub const WATER_BLOCK: Block = Block::WATER;

pub const CHUNK_DIM: u8 = 16;

pub struct VeinSample {
    pub toggle: f32,
    pub ridged: f32,
}

pub struct ChunkDensities {
    pub density: DensityBuffer,
    veins: Option<[DensityBuffer; 2]>,
}

impl ChunkDensities {
    #[must_use]
    pub fn vein_sample(&self, index: usize) -> Option<VeinSample> {
        self.veins.as_ref().map(|[toggle, ridged]| VeinSample {
            toggle: toggle[index],
            ridged: ridged[index],
        })
    }
}

pub enum BlockStateSampler {
    Aquifer(AquiferSampler),
    Ore(OreVeinSampler),
}

impl BlockStateSampler {
    pub fn sample(
        &mut self,
        router: &mut ChunkNoiseRouter,
        ore_random_deriver: &XoroshiroSplitter,
        pos: &Vector3<i32>,
        density: f32,
        veins: Option<&VeinSample>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        match self {
            Self::Aquifer(aquifer) => aquifer.apply(router, pos, density, height_estimator).0,
            Self::Ore(ore) => {
                veins.and_then(|veins| ore.sample(router, ore_random_deriver, pos, veins))
            }
        }
    }
}

pub struct ChainedBlockStateSampler {
    pub(crate) samplers: Box<[BlockStateSampler]>,
}

impl ChainedBlockStateSampler {
    #[must_use]
    pub const fn new(samplers: Box<[BlockStateSampler]>) -> Self {
        Self { samplers }
    }

    fn sample(
        &mut self,
        router: &mut ChunkNoiseRouter,
        ore_random_deriver: &XoroshiroSplitter,
        pos: &Vector3<i32>,
        density: f32,
        veins: Option<&VeinSample>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        for sampler in &mut self.samplers {
            if let Some(state) = sampler.sample(
                router,
                ore_random_deriver,
                pos,
                density,
                veins,
                height_estimator,
            ) {
                return Some(state);
            }
        }
        None
    }
}

pub struct ChunkNoiseGenerator<'a> {
    pub state_sampler: ChainedBlockStateSampler,
    generation_shape: &'a GenerationShapeConfig,
    volume: DensityVolume,
    ore_veins: bool,
    pub router: ChunkNoiseRouter<'a>,
}

impl<'a> ChunkNoiseGenerator<'a> {
    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        noise_router_base: &'a ProtoNoiseRouter,
        random_config: &GlobalRandomConfig,
        volume: DensityVolume,
        generation_shape: &'a GenerationShapeConfig,
        level_sampler: StandardChunkFluidLevelSampler,
        aquifers: bool,
        ore_veins: bool,
        beardifier_structures: Vec<
            crate::generation::noise::router::density_function::beardifier::BeardifierStructure,
        >,
        beardifier_junctions: Vec<
            crate::generation::noise::router::density_function::beardifier::BeardifierJunction,
        >,
        affected_box: Option<pumpkin_util::math::block_box::BlockBox>,
    ) -> Self {
        let builder_options = ChunkNoiseFunctionBuilderOptions::new(
            beardifier_structures,
            beardifier_junctions,
            affected_box,
        );

        let aquifer_sampler = if aquifers {
            let section_x = section_coords::block_to_section(volume.min_block_x);
            let section_z = section_coords::block_to_section(volume.min_block_z);
            AquiferSampler::Aquifer(Box::new(WorldAquiferSampler::new(
                section_x,
                section_z,
                &random_config.aquifer_random_deriver,
                generation_shape.min_y,
                generation_shape.height,
                level_sampler,
            )))
        } else {
            AquiferSampler::SeaLevel(SeaLevelAquiferSampler::new(level_sampler))
        };

        let samplers: Box<[BlockStateSampler]> = if ore_veins {
            Box::new([
                BlockStateSampler::Aquifer(aquifer_sampler),
                BlockStateSampler::Ore(OreVeinSampler),
            ])
        } else {
            Box::new([BlockStateSampler::Aquifer(aquifer_sampler)])
        };
        let state_sampler = ChainedBlockStateSampler::new(samplers);

        let router = if ore_veins {
            ChunkNoiseRouter::generate(noise_router_base, &builder_options)
        } else {
            ChunkNoiseRouter::generate_without_veins(noise_router_base, &builder_options)
        };

        Self {
            state_sampler,
            generation_shape,
            volume,
            ore_veins,
            router,
        }
    }

    #[inline]
    #[must_use]
    pub const fn ore_veins_enabled(&self) -> bool {
        self.ore_veins
    }

    /// Returns the exclusive Y threshold above which non-positive density cells
    /// are guaranteed to be air without invoking aquifer neighbor search.
    #[inline]
    pub fn air_skip_above_y(
        &mut self,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> Option<i32> {
        if self.ore_veins {
            return None;
        }
        match self.state_sampler.samplers.first_mut()? {
            BlockStateSampler::Aquifer(AquiferSampler::Aquifer(aquifer)) => {
                let (skip_y, air_above_y) = aquifer.ensure_skip_sampling_above_y(height_estimator);
                // `apply_internal` checks `sample_y > skip_y` and `fluid.get_block(y) == AIR`
                // whenever `y >= air_above_y`, so `sample_y > skip_y.max(air_above_y - 1)` is air.
                Some(skip_y.max(air_above_y.saturating_sub(1)))
            }
            BlockStateSampler::Aquifer(AquiferSampler::SeaLevel(_)) | BlockStateSampler::Ore(_) => {
                None
            }
        }
    }

    #[must_use]
    pub const fn volume(&self) -> &DensityVolume {
        &self.volume
    }

    pub fn sample_density(&mut self) -> ChunkDensities {
        let mut density = DensityBuffer::acquire(&self.volume);
        // Phase 7 unchained: evaluate `final_density` on a chunk-aligned 4x4x4 coarse grid
        // (5x97x5 = 2,425 points instead of 16x384x16 = 98,304 — 40.5x fewer evaluations)
        // and trilinearly expand into the block buffer. Chunk borders are multiples of 16
        // (divisible by 4), so adjacent chunks share exact corner samples with zero seams.
        if !self.ore_veins
            && self.volume.is_block_step()
            && self.volume.size_x.is_multiple_of(4)
            && self.volume.size_y.is_multiple_of(4)
            && self.volume.size_z.is_multiple_of(4)
        {
            let cells_x = self.volume.size_x / 4;
            let cells_y = self.volume.size_y / 4;
            let cells_z = self.volume.size_z / 4;
            let coarse_vol = DensityVolume::new(
                cells_x + 1,
                cells_y + 1,
                cells_z + 1,
                self.volume.min_block_x,
                self.volume.min_block_y,
                self.volume.min_block_z,
                4,
                4,
                4,
            );
            let mut coarse = DensityBuffer::acquire(&coarse_vol);
            self.router.final_density_volume(&mut coarse, &coarse_vol);

            let out_y = self.volume.size_y;
            let out_x = self.volume.size_x;
            for cz in 0..cells_z {
                for cx in 0..cells_x {
                    let b00 = coarse_vol.index_unchecked(cx, 0, cz);
                    let b10 = coarse_vol.index_unchecked(cx + 1, 0, cz);
                    let b01 = coarse_vol.index_unchecked(cx, 0, cz + 1);
                    let b11 = coarse_vol.index_unchecked(cx + 1, 0, cz + 1);
                    for cy in 0..cells_y {
                        let c000 = coarse[b00 + cy];
                        let c010 = coarse[b00 + cy + 1];
                        let c100 = coarse[b10 + cy];
                        let c110 = coarse[b10 + cy + 1];
                        let c001 = coarse[b01 + cy];
                        let c011 = coarse[b01 + cy + 1];
                        let c101 = coarse[b11 + cy];
                        let c111 = coarse[b11 + cy + 1];
                        let y_base = cy * 4;
                        for dz in 0..4usize {
                            let az = dz as f32 * 0.25;
                            let v00 = c000 + az * (c001 - c000);
                            let v01 = c010 + az * (c011 - c010);
                            let v10 = c100 + az * (c101 - c100);
                            let v11 = c110 + az * (c111 - c110);
                            let oz = cz * 4 + dz;
                            for dx in 0..4usize {
                                let ax = dx as f32 * 0.25;
                                let v0 = v00 + ax * (v10 - v00);
                                let v1 = v01 + ax * (v11 - v01);
                                let step_y = (v1 - v0) * 0.25;
                                let ox = cx * 4 + dx;
                                let dst = (ox + oz * out_x) * out_y + y_base;
                                density[dst] = v0;
                                density[dst + 1] = v0 + step_y;
                                density[dst + 2] = v0 + step_y * 2.0;
                                density[dst + 3] = v0 + step_y * 3.0;
                            }
                        }
                    }
                }
            }
        } else {
            self.router.final_density_volume(&mut density, &self.volume);
        }
        let veins = self.ore_veins.then(|| {
            let mut toggle = DensityBuffer::acquire(&self.volume);
            self.router.vein_toggle_volume(&mut toggle, &self.volume);
            let mut ridged = DensityBuffer::acquire(&self.volume);
            self.router.vein_ridged_volume(&mut ridged, &self.volume);
            [toggle, ridged]
        });
        ChunkDensities { density, veins }
    }

    pub fn sample_block_state(
        &mut self,
        ore_random_deriver: &XoroshiroSplitter,
        pos: &Vector3<i32>,
        density: f32,
        veins: Option<&VeinSample>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        self.state_sampler.sample(
            &mut self.router,
            ore_random_deriver,
            pos,
            density,
            veins,
            height_estimator,
        )
    }

    #[inline]
    #[must_use]
    pub const fn min_y(&self) -> i8 {
        self.generation_shape.min_y
    }

    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.generation_shape.height
    }

    #[must_use]
    pub fn into_aquifer(self) -> Option<Box<WorldAquiferSampler>> {
        for sampler in self.state_sampler.samplers {
            if let BlockStateSampler::Aquifer(AquiferSampler::Aquifer(aquifer)) = sampler {
                return Some(aquifer);
            }
        }
        None
    }
}
