use std::sync::{
    Arc,
    atomic::{AtomicI32, Ordering},
};

use dashmap::DashMap;
use pumpkin_data::noise_router::WrapperType;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::generation::{biome_coords, positions::chunk_pos};

const SURFACE_TILE_SIZE: usize = 64; // 8x8 biome columns (32x32 blocks)
const SURFACE_UNSET: i32 = i32::MIN;
const MAX_SHARED_TILES: usize = 16_384; // ~4 MiB cap covering 65,536 chunks

/// Dimension-wide lock-free tile cache for preliminary surface height estimates.
///
/// Preliminary surface heights depend solely on the world seed and `(biome_x, biome_z)`,
/// so sharing 8x8 biome-column tiles across chunks avoids recomputing the same
/// 7x7 chunk neighborhood columns in aquifers, surface rules, carvers, and structures.
pub struct SharedSurfaceHeightCache {
    tiles: DashMap<u64, Arc<[AtomicI32; SURFACE_TILE_SIZE]>, FxBuildHasher>,
}

impl SharedSurfaceHeightCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            tiles: DashMap::with_hasher(FxBuildHasher),
        }
    }

    fn get_or_create_tile(&self, tile_key: u64) -> Arc<[AtomicI32; SURFACE_TILE_SIZE]> {
        if let Some(existing) = self.tiles.get(&tile_key) {
            return Arc::clone(&existing);
        }
        if self.tiles.len() >= MAX_SHARED_TILES {
            self.tiles.clear();
        }
        Arc::clone(
            self.tiles
                .entry(tile_key)
                .or_insert_with(|| Arc::new(std::array::from_fn(|_| AtomicI32::new(SURFACE_UNSET))))
                .value(),
        )
    }
}

impl Default for SharedSurfaceHeightCache {
    fn default() -> Self {
        Self::new()
    }
}

use super::{
    chunk_density_function::{Cache, ChunkSpecificNoiseFunctionComponent},
    chunk_noise_router::ChunkNoiseFunctionComponent,
    density_function::{NoiseFunctionComponentRange, PassThrough},
    proto_noise_router::{
        BEARDIFIER_ZERO_CONSTANT, ProtoNoiseFunctionComponent, ProtoSurfaceEstimator,
    },
};

pub struct SurfaceHeightSamplerBuilderOptions {
    // Minimum y level to check
    minimum_y: i32,
    // Maximum y level to check
    maximum_y: i32,
    y_level_step_count: usize,
}

impl SurfaceHeightSamplerBuilderOptions {
    #[must_use]
    pub const fn new(minimum_y: i32, maximum_y: i32, y_level_step_count: usize) -> Self {
        Self {
            minimum_y,
            maximum_y,
            y_level_step_count,
        }
    }
}

pub struct SurfaceHeightEstimateSampler<'a> {
    minimum_y: i32,
    maximum_y: i32,
    y_level_step_count: usize,

    base: &'a ProtoSurfaceEstimator,
    component_stack: Option<Box<[ChunkNoiseFunctionComponent<'a>]>>,

    shared: Option<&'a SharedSurfaceHeightCache>,
    last_tile_key: u64,
    last_tile: Option<Arc<[AtomicI32; SURFACE_TILE_SIZE]>>,

    cache: FxHashMap<u64, i32>,
}

impl<'a> SurfaceHeightEstimateSampler<'a> {
    pub fn estimate_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        let biome_x = biome_coords::from_block(block_x);
        let biome_z = biome_coords::from_block(block_z);
        let biome_aligned_x = biome_coords::to_block(biome_x);
        let biome_aligned_z = biome_coords::to_block(biome_z);

        if let Some(shared) = self.shared {
            let tile_x = biome_x >> 3;
            let tile_z = biome_z >> 3;
            let tile_key = chunk_pos::packed(tile_x as u64, tile_z as u64);
            let slot = (((biome_x & 7) << 3) | (biome_z & 7)) as usize;

            if self.last_tile_key != tile_key || self.last_tile.is_none() {
                self.last_tile = Some(shared.get_or_create_tile(tile_key));
                self.last_tile_key = tile_key;
            }
            if let Some(tile) = &self.last_tile {
                let cached = tile[slot].load(Ordering::Relaxed);
                if cached != SURFACE_UNSET {
                    return cached;
                }
            }
            let estimate = self.calculate_height_estimate(biome_aligned_x, biome_aligned_z);
            if estimate != SURFACE_UNSET
                && let Some(tile) = &self.last_tile
            {
                tile[slot].store(estimate, Ordering::Relaxed);
            }
            return estimate;
        }

        let packed_column = chunk_pos::packed(biome_aligned_x as u64, biome_aligned_z as u64);
        if let Some(&estimate) = self.cache.get(&packed_column) {
            return estimate;
        }

        let estimate = self.calculate_height_estimate(biome_aligned_x, biome_aligned_z);
        self.cache.insert(packed_column, estimate);
        estimate
    }

    fn calculate_height_estimate(&mut self, aligned_x: i32, aligned_z: i32) -> i32 {
        let pos = Vector3::new(aligned_x, 0, aligned_z);
        let base = self.base;
        let component_stack = self
            .component_stack
            .get_or_insert_with(|| Self::build_component_stack(base));

        // If the top-most component is FindTopSurface, we want to perform a precise search
        // rather than the coarse cell-stepping search it does internally.
        if let Some(ChunkNoiseFunctionComponent::Dependent(
            crate::generation::noise::router::proto_noise_router::DependentProtoNoiseFunctionComponent::FindTopSurface(fts),
        )) = component_stack.last()
        {
            let upper_bound_index = fts.upper_bound_index();
            let density_index = fts.density_index();
            let cell_height = fts.cell_height();
            let upper = ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=upper_bound_index],
                &pos,
            );

            // First find the coarse cell that contains the surface
            let mut y = (upper / cell_height as f32).floor() as i32 * cell_height;
            while y >= self.minimum_y {
                let density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=density_index],
                    &Vector3::new(aligned_x, y, aligned_z),
                );
                if density > 0.0 {
                    return y;
                }
                y -= cell_height;
            }

            return self.minimum_y;
        }

        let surface_y = ChunkNoiseFunctionComponent::sample_from_stack(component_stack, &pos);
        surface_y.floor() as i32
    }

    #[must_use]
    pub fn generate(
        base: &'a ProtoSurfaceEstimator,
        build_options: &SurfaceHeightSamplerBuilderOptions,
    ) -> Self {
        Self::generate_with_cache(base, build_options, FxHashMap::default())
    }

    #[must_use]
    pub const fn generate_with_cache(
        base: &'a ProtoSurfaceEstimator,
        build_options: &SurfaceHeightSamplerBuilderOptions,
        cache: FxHashMap<u64, i32>,
    ) -> Self {
        Self {
            base,
            component_stack: None,

            maximum_y: build_options.maximum_y,
            minimum_y: build_options.minimum_y,
            y_level_step_count: build_options.y_level_step_count,

            shared: None,
            last_tile_key: u64::MAX,
            last_tile: None,
            cache,
        }
    }

    #[must_use]
    pub fn generate_shared(
        base: &'a ProtoSurfaceEstimator,
        build_options: &SurfaceHeightSamplerBuilderOptions,
        shared: &'a SharedSurfaceHeightCache,
    ) -> Self {
        Self {
            base,
            component_stack: None,

            maximum_y: build_options.maximum_y,
            minimum_y: build_options.minimum_y,
            y_level_step_count: build_options.y_level_step_count,

            shared: Some(shared),
            last_tile_key: u64::MAX,
            last_tile: None,
            cache: FxHashMap::default(),
        }
    }

    fn build_component_stack(
        base: &'a ProtoSurfaceEstimator,
    ) -> Box<[ChunkNoiseFunctionComponent<'a>]> {
        let mut component_stack =
            Vec::<ChunkNoiseFunctionComponent>::with_capacity(base.full_component_stack.len());
        for base_component in &base.full_component_stack {
            let chunk_component = match base_component {
                ProtoNoiseFunctionComponent::Dependent(dependent) => {
                    ChunkNoiseFunctionComponent::Dependent(dependent)
                }
                ProtoNoiseFunctionComponent::Independent(independent) => {
                    ChunkNoiseFunctionComponent::Independent(independent)
                }
                ProtoNoiseFunctionComponent::PassThrough(pass_through) => {
                    ChunkNoiseFunctionComponent::PassThrough(pass_through.clone())
                }
                ProtoNoiseFunctionComponent::Beardifier(_) => {
                    ChunkNoiseFunctionComponent::Independent(&BEARDIFIER_ZERO_CONSTANT)
                }
                ProtoNoiseFunctionComponent::Wrapper(wrapper) => {
                    //NOTE: Due to our previous invariant with the proto-function, it is guaranteed
                    // that the wrapped function is already on the stack
                    let min_value = component_stack[wrapper.input_index].min();
                    let max_value = component_stack[wrapper.input_index].max();

                    match wrapper.wrapper_type {
                        WrapperType::Cache => ChunkNoiseFunctionComponent::Chunk(
                            ChunkSpecificNoiseFunctionComponent::Cache(Cache::new(
                                wrapper.input_index,
                                min_value,
                                max_value,
                            )),
                        ),
                        WrapperType::Interpolated { .. } => {
                            ChunkNoiseFunctionComponent::PassThrough(PassThrough::new(
                                wrapper.input_index,
                                min_value,
                                max_value,
                            ))
                        }
                    }
                }
            };
            component_stack.push(chunk_component);
        }

        component_stack.into_boxed_slice()
    }

    #[must_use]
    pub fn into_cache(self) -> FxHashMap<u64, i32> {
        self.cache
    }
}
