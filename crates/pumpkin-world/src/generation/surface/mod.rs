use pumpkin_data::{
    Block, BlockStateId,
    chunk::{Biome, DoublePerlinNoiseParameters},
    material_rule::{
        AboveYMaterialCondition, MaterialCondition, MaterialRule, NoiseThresholdMaterialCondition,
        NotMaterialCondition, StoneDepthMaterialCondition, VerticalGradientMaterialCondition,
        WaterMaterialCondition,
    },
};
use pumpkin_util::{
    math::{lerp2, vertical_surface_type::VerticalSurfaceType},
    random::{RandomImpl, xoroshiro128::XoroshiroSplitter},
};

use terrain::SurfaceTerrainBuilder;

use crate::{
    ProtoChunk,
    generation::{positions::chunk_pos, section_coords},
};

use super::{
    noise::perlin::DoublePerlinNoiseSampler,
    noise::router::{
        chunk_noise_router::ChunkVeinRouter,
        density_volume::{DensityBuffer, DensityVolume},
        proto_noise_router::DoublePerlinNoiseBuilder,
        surface_height_sampler::SurfaceHeightEstimateSampler,
    },
};

pub mod rule;
pub mod terrain;

pub struct MaterialRuleContext<'a> {
    pub min_y: i8,
    pub height: u16,
    pub random_deriver: &'a XoroshiroSplitter,
    pub legacy_random_source: bool,
    pub world_seed: u64,
    fluid_height: i32,
    pub block_pos_x: i32,
    pub block_pos_y: i32,
    pub block_pos_z: i32,
    pub biome: Option<&'a Biome>,
    pub(crate) surface_biomes:
        Option<&'a crate::chunk_system::generation_cache::SurfaceBiomeNeighborhood>,
    pub run_depth: i32,
    pub secondary_depth: f32,
    packed_chunk_pos: i64,
    estimated_surface_heights: [i32; 4],
    last_unique_horizontal_pos_value: i64,
    last_est_heiht_unique_horizontal_pos_value: i64,
    unique_horizontal_pos_value: i64,
    surface_min_y: i32,
    pub surface_noise: &'a DoublePerlinNoiseSampler,
    pub secondary_noise: &'a DoublePerlinNoiseSampler,
    pub stone_depth_below: i32,
    pub stone_depth_above: i32,
    /// When `Some(min_y)`, `stone_depth_below` is computed lazily on demand from
    /// `chunk` rather than scanning every column segment eagerly.
    pub lazy_ceiling_min: Option<i32>,
    pub terrain_builder: &'a SurfaceTerrainBuilder,
    pub sea_level: i32,
    steep_material_condition: Option<bool>,
    /// Pre-baked noise samplers shared across all chunks in this dimension.
    pub prebaked_noise_samplers: &'a [(usize, DoublePerlinNoiseSampler)],
    /// Pre-baked `VerticalGradient` splitters shared across all chunks in this dimension.
    pub prebaked_gradient_splitters: &'a [((u64, u64), XoroshiroSplitter)],
    /// Pre-computed `LegacyRand::from_seed(world_seed).next_i64()` for legacy worlds.
    pub legacy_root_seed: Option<i64>,
    /// Per-column cached `NoiseThreshold` values keyed by `(unique_horizontal_pos_value, value)`
    /// for up to 16 pre-baked samplers (`NoiseThreshold` only depends on `(x, z)`).
    cached_prebaked_noise_vals: [(i64, f64); 16],
    /// Fallback samplers for any dynamic noise not present in `prebaked_noise_samplers`.
    noise_threshold_samplers: Vec<(usize, DoublePerlinNoiseSampler)>,
    pub vein_context: Option<&'a mut VeinContext<'a>>,
}

pub struct VeinContext<'a> {
    pub volume: DensityVolume,
    pub vein_toggle: DensityBuffer,
    pub vein_ridged: Option<DensityBuffer>,
    pub router: ChunkVeinRouter<'a>,
    pub ore_random_deriver: &'a XoroshiroSplitter,
    pub has_iron: bool,
    pub has_copper: bool,
}

/// Walks a `MaterialRule` tree once at dimension startup to collect every distinct
/// `NoiseThreshold` sampler and `VerticalGradient` splitter so per-chunk surface
/// generation performs zero sampler or splitter construction.
pub fn collect_prebaked_surface_samplers(
    rule: &MaterialRule,
    random_deriver: &XoroshiroSplitter,
    legacy_random_source: bool,
    world_seed: u64,
    noise_samplers: &mut Vec<(usize, DoublePerlinNoiseSampler)>,
    gradient_splitters: &mut Vec<((u64, u64), XoroshiroSplitter)>,
) {
    fn visit_cond(
        cond: &MaterialCondition,
        random_deriver: &XoroshiroSplitter,
        legacy_random_source: bool,
        world_seed: u64,
        noise_samplers: &mut Vec<(usize, DoublePerlinNoiseSampler)>,
        gradient_splitters: &mut Vec<((u64, u64), XoroshiroSplitter)>,
    ) {
        match cond {
            MaterialCondition::NoiseThreshold(nt) => {
                if !noise_samplers.iter().any(|(id, _)| *id == nt.noise.id) {
                    let sampler = DoublePerlinNoiseBuilder::get_noise_sampler(
                        random_deriver,
                        legacy_random_source,
                        world_seed,
                        &nt.noise,
                    );
                    noise_samplers.push((nt.noise.id, sampler));
                }
            }
            MaterialCondition::VerticalGradient(vg) => {
                let key = (vg.random_lo, vg.random_hi);
                if !gradient_splitters.iter().any(|(k, _)| *k == key) {
                    let splitter = random_deriver
                        .from_lo_and_hi(vg.random_lo, vg.random_hi)
                        .next_splitter();
                    gradient_splitters.push((key, splitter));
                }
            }
            MaterialCondition::Not(not) => visit_cond(
                not.invert,
                random_deriver,
                legacy_random_source,
                world_seed,
                noise_samplers,
                gradient_splitters,
            ),
            MaterialCondition::Biome(_)
            | MaterialCondition::YAbove(_)
            | MaterialCondition::Water(_)
            | MaterialCondition::Temperature
            | MaterialCondition::Steep
            | MaterialCondition::Hole(_)
            | MaterialCondition::AbovePreliminarySurface(_)
            | MaterialCondition::StoneDepth(_) => {}
        }
    }

    match rule {
        MaterialRule::Sequence(seq) => {
            for child in seq.sequence {
                collect_prebaked_surface_samplers(
                    child,
                    random_deriver,
                    legacy_random_source,
                    world_seed,
                    noise_samplers,
                    gradient_splitters,
                );
            }
        }
        MaterialRule::Condition(cond) => {
            visit_cond(
                &cond.if_true,
                random_deriver,
                legacy_random_source,
                world_seed,
                noise_samplers,
                gradient_splitters,
            );
            collect_prebaked_surface_samplers(
                cond.then_run,
                random_deriver,
                legacy_random_source,
                world_seed,
                noise_samplers,
                gradient_splitters,
            );
        }
        MaterialRule::Block(_) | MaterialRule::Badlands(_) | MaterialRule::OreVein(_) => {}
    }
}

#[inline]
pub fn find_prebaked_noise_index(
    samplers: &[(usize, DoublePerlinNoiseSampler)],
    noise_id: usize,
) -> Option<u8> {
    samplers
        .iter()
        .position(|(id, _)| *id == noise_id)
        .and_then(|i| u8::try_from(i).ok())
}

#[inline]
pub fn find_prebaked_gradient_index(
    splitters: &[((u64, u64), XoroshiroSplitter)],
    lo: u64,
    hi: u64,
) -> Option<u8> {
    splitters
        .iter()
        .position(|(k, _)| *k == (lo, hi))
        .and_then(|i| u8::try_from(i).ok())
}

#[allow(dead_code)]
const _: fn(&DoublePerlinNoiseParameters) -> usize = |p| p.id;

impl VeinContext<'_> {
    pub fn get_density(&mut self, is_iron: bool, x: i32, y: i32, z: i32) -> f32 {
        let Some(index) = self.volume.index_of_block(x, y, z) else {
            return -1.0;
        };
        if (is_iron && !self.has_iron) || (!is_iron && !self.has_copper) {
            return -1.0;
        }
        let toggle = self.vein_toggle[index];
        let input = if is_iron {
            if !(-60..-8).contains(&y) {
                return -1.0;
            }
            let closest_to_bound = (-8 - y).min(y - -60) as f32;
            let edge_roundoff = (closest_to_bound.clamp(0.0, 20.0) * 0.01) - 0.2;
            -toggle - 0.4 + edge_roundoff
        } else {
            if !(0..50).contains(&y) {
                return -1.0;
            }
            let closest_to_bound = (50 - y).min(y) as f32;
            let edge_roundoff = (closest_to_bound.clamp(0.0, 20.0) * 0.01) - 0.2;
            toggle - 0.4 + edge_roundoff
        };
        if input < 0.0 {
            return -1.0;
        }
        let vein_ridged = self.vein_ridged.get_or_insert_with(|| {
            let mut ridged = DensityBuffer::acquire(&self.volume);
            self.router.vein_ridged_volume(&mut ridged, &self.volume);
            ridged
        });
        if vein_ridged[index] < 0.0 {
            return -1.0;
        }
        0.7
    }

    #[must_use]
    pub fn get_richness(&self, x: i32, y: i32, z: i32) -> f32 {
        let Some(index) = self.volume.index_of_block(x, y, z) else {
            return 0.0;
        };
        let toggle = self.vein_toggle[index];
        toggle.abs().clamp(0.4, 0.6) - 0.3
    }

    pub fn get_filler_gap(&mut self, x: i32, y: i32, z: i32) -> f32 {
        self.router
            .vein_gap(&pumpkin_util::math::vector3::Vector3::new(x, y, z))
    }
}

impl<'a> MaterialRuleContext<'a> {
    #[expect(clippy::too_many_arguments)]
    pub const fn new(
        min_y: i8,
        height: u16,
        random_deriver: &'a XoroshiroSplitter,
        legacy_random_source: bool,
        world_seed: u64,
        terrain_builder: &'a SurfaceTerrainBuilder,
        surface_noise: &'a DoublePerlinNoiseSampler,
        secondary_noise: &'a DoublePerlinNoiseSampler,
        sea_level: i32,
    ) -> Self {
        const HORIZONTAL_POS: i64 = -i64::MAX; // Vanilla
        Self {
            min_y,
            height,
            estimated_surface_heights: [0, 0, 0, 0],
            surface_min_y: 0,
            packed_chunk_pos: i64::MAX,
            unique_horizontal_pos_value: HORIZONTAL_POS - 1, // Because pre increment
            last_unique_horizontal_pos_value: HORIZONTAL_POS - 1,
            last_est_heiht_unique_horizontal_pos_value: HORIZONTAL_POS - 1,
            random_deriver,
            legacy_random_source,
            world_seed,
            terrain_builder,
            fluid_height: 0,
            block_pos_x: 0,
            block_pos_y: 0,
            block_pos_z: 0,
            biome: None,
            surface_biomes: None,
            run_depth: 0,
            secondary_depth: 0.0,
            surface_noise,
            secondary_noise,
            stone_depth_below: 0,
            stone_depth_above: 0,
            lazy_ceiling_min: None,
            sea_level,
            steep_material_condition: None,
            prebaked_noise_samplers: &[],
            prebaked_gradient_splitters: &[],
            legacy_root_seed: None,
            cached_prebaked_noise_vals: [(HORIZONTAL_POS - 1, 0.0); 16],
            noise_threshold_samplers: Vec::new(),
            vein_context: None,
        }
    }

    pub const fn with_prebaked(
        mut self,
        prebaked_noise_samplers: &'a [(usize, DoublePerlinNoiseSampler)],
        prebaked_gradient_splitters: &'a [((u64, u64), XoroshiroSplitter)],
        legacy_root_seed: i64,
    ) -> Self {
        self.prebaked_noise_samplers = prebaked_noise_samplers;
        self.prebaked_gradient_splitters = prebaked_gradient_splitters;
        self.legacy_root_seed = Some(legacy_root_seed);
        self
    }

    #[inline]
    pub fn sample_prebaked_noise(&mut self, sampler_idx: usize) -> f64 {
        let hpos = self.unique_horizontal_pos_value;
        if sampler_idx < self.cached_prebaked_noise_vals.len() {
            let entry = &mut self.cached_prebaked_noise_vals[sampler_idx];
            if entry.0 == hpos {
                return entry.1;
            }
            let val = f64::from(self.prebaked_noise_samplers[sampler_idx].1.sample(
                self.block_pos_x as f64,
                0.0,
                self.block_pos_z as f64,
            ));
            *entry = (hpos, val);
            return val;
        }
        f64::from(self.prebaked_noise_samplers[sampler_idx].1.sample(
            self.block_pos_x as f64,
            0.0,
            self.block_pos_z as f64,
        ))
    }

    #[inline]
    pub fn get_stone_depth_below(&mut self, chunk: &ProtoChunk) -> i32 {
        let Some(mut ceiling_min) = self.lazy_ceiling_min else {
            return self.stone_depth_below;
        };
        let y = self.block_pos_y;
        if ceiling_min >= y {
            let min_y_i8 = chunk.bottom_y();
            let min_y = i32::from(min_y_i8);
            let local_x = self.block_pos_x & 15;
            let local_z = self.block_pos_z & 15;
            ceiling_min = i32::from(min_y_i8 << 4);
            for search_y in ((min_y - 1)..y).rev() {
                if search_y < min_y {
                    ceiling_min = search_y + 1;
                    break;
                }
                let state_id = chunk.get_block_state_raw(local_x, search_y - min_y, local_z);
                if state_id == BlockStateId::AIR {
                    ceiling_min = search_y + 1;
                    break;
                }
                let block_id = state_id.to_block_id();
                if block_id == Block::AIR.id
                    || block_id == Block::WATER.id
                    || block_id == Block::LAVA.id
                {
                    ceiling_min = search_y + 1;
                    break;
                }
            }
            self.lazy_ceiling_min = Some(ceiling_min);
        }
        y - ceiling_min + 1
    }

    #[inline]
    pub fn get_steep(&mut self, chunk: &ProtoChunk) -> bool {
        if let Some(steep) = self.steep_material_condition {
            return steep;
        }
        let steep = steep_material_condition(chunk, self.block_pos_x, self.block_pos_z);
        self.steep_material_condition = Some(steep);
        steep
    }

    pub fn try_apply_ore_vein(
        &mut self,
        rule: &pumpkin_data::material_rule::OreVeinMaterialRule,
    ) -> Option<&'static pumpkin_data::BlockState> {
        let block_y = self.block_pos_y;
        if block_y < rule.min_y || block_y >= rule.max_y {
            return None;
        }

        let vein_context = self.vein_context.as_deref_mut()?;
        let density =
            vein_context.get_density(rule.is_iron, self.block_pos_x, block_y, self.block_pos_z);
        if density <= 0.0 {
            return None;
        }

        let mut random =
            vein_context
                .ore_random_deriver
                .split_pos(self.block_pos_x, block_y, self.block_pos_z);
        if random.next_f32() > density {
            return None;
        }

        let richness = vein_context.get_richness(self.block_pos_x, block_y, self.block_pos_z);
        if random.next_f32() < richness
            && vein_context.get_filler_gap(self.block_pos_x, block_y, self.block_pos_z) < 0.0
        {
            Some(if random.next_f32() < rule.raw_ore_chance {
                rule.raw_ore_block
            } else {
                rule.ore_block
            })
        } else {
            Some(rule.filler_block)
        }
    }

    fn sample_run_depth(&self) -> i32 {
        let noise = f64::from(self.surface_noise.sample(
            self.block_pos_x as f64,
            0.0,
            self.block_pos_z as f64,
        ));
        let rand_val = if self.legacy_random_source {
            use pumpkin_util::random::{RandomImpl, hash_block_pos, legacy_rand::LegacyRand};
            let factory_seed = self.legacy_root_seed.unwrap_or_else(|| {
                let mut root = LegacyRand::from_seed(self.world_seed);
                root.next_i64()
            }) as u64;
            let pos_seed = hash_block_pos(self.block_pos_x, 0, self.block_pos_z) as u64;
            let mut rand = LegacyRand::from_seed(pos_seed ^ factory_seed);
            rand.next_f64()
        } else {
            self.random_deriver
                .split_pos(self.block_pos_x, 0, self.block_pos_z)
                .next_f64()
        };
        (noise * 2.75 + 3.0 + rand_val * 0.25) as i32
    }

    pub fn init_horizontal(&mut self, x: i32, z: i32) {
        self.unique_horizontal_pos_value += 1;
        self.block_pos_x = x;
        self.block_pos_z = z;
        self.steep_material_condition = None;
        self.run_depth = self.sample_run_depth();
    }

    pub const fn init_vertical(
        &mut self,
        stone_depth_above: i32,
        stone_depth_below: i32,
        y: i32,
        fluid_height: i32,
    ) {
        self.block_pos_y = y;
        self.fluid_height = fluid_height;
        self.stone_depth_below = stone_depth_below;
        self.stone_depth_above = stone_depth_above;
        self.biome = None;
    }

    #[expect(
        clippy::panic,
        reason = "surface scheduling guarantees a complete 3x3 biome neighborhood"
    )]
    pub fn get_biome(&mut self, chunk: &ProtoChunk) -> &'a Biome {
        if let Some(biome) = self.biome {
            return biome;
        }
        let biome = if let Some(surface_biomes) = self.surface_biomes {
            if let Some(single_id) = surface_biomes.single_biome() {
                Biome::from_id(single_id).unwrap_or(&Biome::PLAINS)
            } else {
                let Some(biome_id) = chunk.get_terrain_gen_biome_id_from_neighborhood(
                    surface_biomes,
                    self.block_pos_x,
                    self.block_pos_y,
                    self.block_pos_z,
                ) else {
                    panic!("surface biome neighborhood must cover fuzzy biome lookup");
                };
                Biome::from_id(biome_id).unwrap_or(&Biome::PLAINS)
            }
        } else {
            chunk.get_terrain_gen_biome(self.block_pos_x, self.block_pos_y, self.block_pos_z)
        };
        self.biome = Some(biome);
        biome
    }

    pub fn get_secondary_depth(&mut self) -> f32 {
        if self.last_unique_horizontal_pos_value != self.unique_horizontal_pos_value {
            self.last_unique_horizontal_pos_value = self.unique_horizontal_pos_value;
            self.secondary_depth =
                self.secondary_noise
                    .sample(self.block_pos_x as f64, 0.0, self.block_pos_z as f64);
        }
        self.secondary_depth
    }

    pub const fn set_steep_material_condition(&mut self, steep: bool) {
        self.steep_material_condition = Some(steep);
    }
}

pub fn test_condition(
    condition: &MaterialCondition,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> bool {
    match condition {
        MaterialCondition::Biome(biome) => {
            BiomeMaterialCondition::test(biome.biome_is, chunk, context)
        }
        MaterialCondition::NoiseThreshold(noise_threshold) => {
            test_noise_threshold(noise_threshold, context)
        }
        MaterialCondition::VerticalGradient(vertical_gradient) => {
            test_vertical_gradient(vertical_gradient, context)
        }
        MaterialCondition::YAbove(above_y) => test_above_y_material(above_y, context),
        MaterialCondition::Water(water) => test_water_material(water, context),
        MaterialCondition::Temperature => {
            let biome = context.get_biome(chunk);
            let temperature = biome.weather.compute_temperature(
                context.block_pos_x as f64,
                context.block_pos_y,
                context.block_pos_z as f64,
                context.sea_level,
            );
            temperature < 0.15f32
        }
        MaterialCondition::Steep => context.get_steep(chunk),
        MaterialCondition::Not(not) => {
            test_not_material(not, chunk, context, surface_height_estimate_sampler)
        }
        MaterialCondition::Hole(_hole) => HoleMaterialCondition::test(context),
        MaterialCondition::AbovePreliminarySurface(_above) => {
            SurfaceMaterialCondition::test(context, surface_height_estimate_sampler)
        }
        MaterialCondition::StoneDepth(stone_depth) => test_stone_depth(stone_depth, chunk, context),
    }
}

#[must_use]
pub fn steep_material_condition(chunk: &ProtoChunk, block_x: i32, block_z: i32) -> bool {
    let local_x = block_x & 15;
    let local_z = block_z & 15;

    let local_z_sub = 0.max(local_z - 1);
    let local_z_add = 15.min(local_z + 1);

    let sub_height = chunk.top_block_height_exclusive(local_x, local_z_sub);
    let add_height = chunk.top_block_height_exclusive(local_x, local_z_add);

    if add_height >= sub_height + 4 {
        return true;
    }

    let local_x_sub = 0.max(local_x - 1);
    let local_x_add = 15.min(local_x + 1);

    let sub_height = chunk.top_block_height_exclusive(local_x_sub, local_z);
    let add_height = chunk.top_block_height_exclusive(local_x_add, local_z);

    sub_height >= add_height + 4
}

pub struct HoleMaterialCondition;

impl HoleMaterialCondition {
    pub const fn test(context: &MaterialRuleContext) -> bool {
        context.run_depth <= 0
    }
}

pub const fn test_above_y_material(
    condition: &AboveYMaterialCondition,
    context: &MaterialRuleContext,
) -> bool {
    context.block_pos_y
        + if condition.add_stone_depth {
            context.stone_depth_above
        } else {
            0
        }
        >= condition.anchor.get_y(context.min_y as i16, context.height)
            + context.run_depth * condition.surface_depth_multiplier
}

pub fn test_not_material(
    condition: &NotMaterialCondition,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> bool {
    !test_condition(
        condition.invert,
        chunk,
        context,
        surface_height_estimate_sampler,
    )
}

pub struct SurfaceMaterialCondition;

impl SurfaceMaterialCondition {
    pub fn test(
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> bool {
        context.block_pos_y >= estimate_surface_height(context, surface_height_estimate_sampler)
    }
}

pub fn estimate_surface_height(
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> i32 {
    if context.last_est_heiht_unique_horizontal_pos_value != context.unique_horizontal_pos_value {
        context.last_est_heiht_unique_horizontal_pos_value = context.unique_horizontal_pos_value;
        let x = section_coords::block_to_section(context.block_pos_x);
        let z = section_coords::block_to_section(context.block_pos_z);
        let packed = chunk_pos::packed(x as u64, z as u64) as i64;
        if context.packed_chunk_pos != packed {
            context.packed_chunk_pos = packed;
            context.estimated_surface_heights[0] = surface_height_estimate_sampler.estimate_height(
                section_coords::section_to_block(x),
                section_coords::section_to_block(z),
            );
            context.estimated_surface_heights[1] = surface_height_estimate_sampler.estimate_height(
                section_coords::section_to_block(x + 1),
                section_coords::section_to_block(z),
            );
            context.estimated_surface_heights[2] = surface_height_estimate_sampler.estimate_height(
                section_coords::section_to_block(x),
                section_coords::section_to_block(z + 1),
            );
            context.estimated_surface_heights[3] = surface_height_estimate_sampler.estimate_height(
                section_coords::section_to_block(x + 1),
                section_coords::section_to_block(z + 1),
            );
        }
        let surface = lerp2(
            ((context.block_pos_x & 15) as f32 / 16.0) as f64,
            ((context.block_pos_z & 15) as f32 / 16.0) as f64,
            context.estimated_surface_heights[0] as f64,
            context.estimated_surface_heights[1] as f64,
            context.estimated_surface_heights[2] as f64,
            context.estimated_surface_heights[3] as f64,
        )
        .floor() as i32;
        context.surface_min_y = surface.saturating_add(context.run_depth) - 8;
    }
    context.surface_min_y
}

pub struct BiomeMaterialCondition;

impl BiomeMaterialCondition {
    pub fn test(
        biome_is: &[&'static Biome],
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
    ) -> bool {
        if context.biome.is_none()
            && let Some(surface_biomes) = context.surface_biomes
            && !biome_is.iter().any(|b| surface_biomes.contains_biome(b.id))
        {
            return false;
        }
        let current = context.get_biome(chunk);
        biome_is.contains(&current)
    }
}

pub fn test_noise_threshold(
    condition: &NoiseThresholdMaterialCondition,
    context: &mut MaterialRuleContext,
) -> bool {
    if let Some(idx) = context
        .prebaked_noise_samplers
        .iter()
        .position(|(id, _)| *id == condition.noise.id)
    {
        let value = context.sample_prebaked_noise(idx);
        return value >= condition.min_threshold && value <= condition.max_threshold;
    }
    let cached = context
        .noise_threshold_samplers
        .iter()
        .position(|(id, _)| *id == condition.noise.id);
    let index = cached.unwrap_or_else(|| {
        let sampler = DoublePerlinNoiseBuilder::get_noise_sampler(
            context.random_deriver,
            context.legacy_random_source,
            context.world_seed,
            &condition.noise,
        );
        context
            .noise_threshold_samplers
            .push((condition.noise.id, sampler));
        context.noise_threshold_samplers.len() - 1
    });
    let value = f64::from(context.noise_threshold_samplers[index].1.sample(
        context.block_pos_x as f64,
        0.0,
        context.block_pos_z as f64,
    ));
    value >= condition.min_threshold && value <= condition.max_threshold
}

pub fn test_stone_depth(
    condition: &StoneDepthMaterialCondition,
    chunk: &ProtoChunk,
    context: &mut MaterialRuleContext,
) -> bool {
    let stone_depth = match &condition.surface_type {
        VerticalSurfaceType::Ceiling => context.get_stone_depth_below(chunk),
        VerticalSurfaceType::Floor => context.stone_depth_above,
    };
    let depth = if condition.add_surface_depth {
        context.run_depth
    } else {
        0
    };
    let depth_range = if condition.secondary_depth_range == 0 {
        0
    } else {
        let sec = f64::from(context.get_secondary_depth());
        (f64::midpoint(sec, 1.0) * f64::from(condition.secondary_depth_range)) as i32
    };
    stone_depth <= 1 + condition.offset + depth + depth_range
}

pub const fn test_water_material(
    condition: &WaterMaterialCondition,
    context: &MaterialRuleContext,
) -> bool {
    context.fluid_height == i32::MIN
        || context.block_pos_y
            + (if condition.add_stone_depth {
                context.stone_depth_above
            } else {
                0
            })
            >= context.fluid_height
                + condition.offset
                + context.run_depth * condition.surface_depth_multiplier
}

#[inline]
pub fn test_vertical_gradient_resolved(
    true_at: i32,
    false_at: i32,
    splitter_idx: Option<u8>,
    random_lo: u64,
    random_hi: u64,
    context: &MaterialRuleContext,
) -> bool {
    let block_y = context.block_pos_y;
    if block_y <= true_at {
        return true;
    }
    if block_y >= false_at {
        return false;
    }
    let mapped = pumpkin_util::math::map(block_y as f32, true_at as f32, false_at as f32, 1.0, 0.0);
    if context.legacy_random_source {
        use pumpkin_util::random::{RandomImpl, hash_block_pos, legacy_rand::LegacyRand};
        let name_hash = match random_lo {
            13544455532117611141 => 2042456806i32, // minecraft:bedrock_floor
            10285458612719284684 => 343340730i32,  // minecraft:bedrock_roof
            10411719568726253007 => -112689504i32, // minecraft:deepslate
            _ => 0i32,
        };
        let root_seed = context.legacy_root_seed.unwrap_or_else(|| {
            let mut root = LegacyRand::from_seed(context.world_seed);
            root.next_i64()
        });
        let mut derived = LegacyRand::from_seed((name_hash as i64 ^ root_seed) as u64);
        let derived_seed = derived.next_i64() as u64;
        let pos_seed = hash_block_pos(context.block_pos_x, block_y, context.block_pos_z) as u64;
        let mut block_rand = LegacyRand::from_seed(pos_seed ^ derived_seed);
        block_rand.next_f32() < mapped
    } else if let Some(idx) = splitter_idx
        && let Some((_, splitter)) = context.prebaked_gradient_splitters.get(usize::from(idx))
    {
        let mut random = splitter.split_pos(context.block_pos_x, block_y, context.block_pos_z);
        random.next_f32() < mapped
    } else {
        let splitter = context
            .random_deriver
            .from_lo_and_hi(random_lo, random_hi)
            .next_splitter();
        let mut random = splitter.split_pos(context.block_pos_x, block_y, context.block_pos_z);
        random.next_f32() < mapped
    }
}

pub fn test_vertical_gradient(
    condition: &VerticalGradientMaterialCondition,
    context: &MaterialRuleContext,
) -> bool {
    let true_at = condition
        .true_at_and_below
        .get_y(context.min_y as i16, context.height);
    let false_at = condition
        .false_at_and_above
        .get_y(context.min_y as i16, context.height);
    let splitter_idx = find_prebaked_gradient_index(
        context.prebaked_gradient_splitters,
        condition.random_lo,
        condition.random_hi,
    );
    test_vertical_gradient_resolved(
        true_at,
        false_at,
        splitter_idx,
        condition.random_lo,
        condition.random_hi,
        context,
    )
}
