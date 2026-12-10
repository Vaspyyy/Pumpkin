use pumpkin_data::block_properties::is_air;
use pumpkin_data::chunk::Biome;
use pumpkin_data::{Block, BlockDirection, BlockStateId};
use pumpkin_util::HeightMap;
use std::collections::HashMap;
use std::sync::LazyLock;

use pumpkin_util::biome::FOLIAGE_NOISE;
use pumpkin_util::math::int_provider::IntProvider;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::random::{RandomGenerator, RandomImpl};

use crate::generation::block_predicate::BlockPredicate;
use crate::generation::height_provider::HeightProvider;
use crate::generation::proto_chunk::GenerationCache;
use crate::world::WorldPortalExt;

use super::configured_features::{CONFIGURED_FEATURES, ConfiguredFeature};

pub static PLACED_FEATURES: LazyLock<
    HashMap<pumpkin_data::placed_feature::PlacedFeature, PlacedFeature>,
> = LazyLock::new(build_placed_features);

/// Precomputed bitmask `[u64; 4]` per `PlacedFeature` discriminant indicating which
/// `Biome.id` values contain that feature in any generation step.
static FEATURE_BIOME_MASKS: LazyLock<Box<[[u64; 4]]>> = LazyLock::new(|| {
    let count = pumpkin_data::placed_feature::PlacedFeature::all_names().len();
    let mut masks = vec![[0u64; 4]; count];
    for id in 0..=u8::MAX {
        if let Some(biome) = Biome::from_id(id) {
            let word = (id >> 6) as usize;
            let bit = 1u64 << (id & 63);
            for step in biome.features {
                for &feature in *step {
                    if let Some(slot) = masks.get_mut(feature as usize) {
                        slot[word] |= bit;
                    }
                }
            }
        }
    }
    masks.into_boxed_slice()
});

/// Zero-allocation stack iterator returned by `PlacementModifier::get_positions`,
/// replacing heap-allocated `Box<dyn Iterator<Item = BlockPos>>`.
pub enum PlacementPositions<'a> {
    Empty,
    Once(Option<BlockPos>),
    Repeat { pos: BlockPos, remaining: usize },
    Slice(std::slice::Iter<'a, BlockPos>),
    Vec(std::vec::IntoIter<BlockPos>),
}

impl PlacementPositions<'_> {
    #[inline]
    #[must_use]
    pub const fn once(pos: BlockPos) -> Self {
        Self::Once(Some(pos))
    }

    #[inline]
    #[must_use]
    pub const fn repeat_n(pos: BlockPos, count: usize) -> Self {
        if count == 0 {
            Self::Empty
        } else {
            Self::Repeat {
                pos,
                remaining: count,
            }
        }
    }
}

impl Iterator for PlacementPositions<'_> {
    type Item = BlockPos;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Once(slot) => slot.take(),
            Self::Repeat { pos, remaining } => {
                if *remaining == 0 {
                    None
                } else {
                    *remaining -= 1;
                    Some(*pos)
                }
            }
            Self::Slice(iter) => iter.next().copied(),
            Self::Vec(iter) => iter.next(),
        }
    }
}

pub enum PlacedFeatureWrapper {
    Direct(PlacedFeature),
    Named(pumpkin_data::placed_feature::PlacedFeature),
}

impl PlacedFeatureWrapper {
    #[must_use]
    pub fn get(&self) -> Option<&PlacedFeature> {
        match self {
            Self::Named(name) => PLACED_FEATURES.get(name),
            Self::Direct(feature) => Some(feature),
        }
    }
}

pub struct PlacedFeature {
    /// The name of the configuired feature
    pub feature: Feature,
    pub placement: Vec<PlacementModifier>,
}

pub enum Feature {
    Named(pumpkin_data::configured_feature::ConfiguredFeature),
    Inlined(Box<ConfiguredFeature>),
}

impl PlacedFeature {
    pub fn generate_in_proto_chunk(
        &self,
        chunk: &mut crate::ProtoChunk,
        block_registry: &dyn crate::world::WorldPortalExt,
        feature_name: pumpkin_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let Some(feature) = (match &self.feature {
            Feature::Named(name) => CONFIGURED_FEATURES.get(name),
            Feature::Inlined(feature) => Some(feature.as_ref()),
        }) else {
            return false;
        };
        if let ConfiguredFeature::SculkPatch(feature) = feature {
            feature.generate_in_proto_chunk(chunk, random, pos)
        } else {
            let min_y = chunk.generation_bottom_y();
            let height = chunk.generation_height();
            self.generate(
                chunk,
                block_registry,
                min_y,
                height,
                feature_name,
                random,
                pos,
            )
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        min_y: i8,
        height: u16,
        feature_name: pumpkin_data::placed_feature::PlacedFeature, // This placed feature
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let feature = match &self.feature {
            Feature::Named(name) => CONFIGURED_FEATURES.get(name),
            Feature::Inlined(feature) => Some(feature.as_ref()),
        };

        generate_with_modifiers(
            chunk,
            0,
            self.placement.len(),
            random,
            pos,
            &|chunk, modifier_index, random, pos| {
                self.placement[modifier_index].get_positions(
                    chunk,
                    block_registry,
                    min_y,
                    height,
                    feature_name,
                    random,
                    pos,
                )
            },
            &|chunk, random, pos| {
                feature.is_some_and(|feature| {
                    feature.generate(
                        chunk,
                        block_registry,
                        min_y,
                        height,
                        feature_name,
                        random,
                        pos,
                    )
                })
            },
        )
    }
}

fn generate_with_modifiers<'a, T, P, G>(
    state: &mut T,
    modifier_index: usize,
    modifier_count: usize,
    random: &mut RandomGenerator,
    pos: BlockPos,
    get_positions: &P,
    generate: &G,
) -> bool
where
    P: Fn(&T, usize, &mut RandomGenerator, BlockPos) -> PlacementPositions<'a>,
    G: Fn(&mut T, &mut RandomGenerator, BlockPos) -> bool,
{
    if modifier_index == modifier_count {
        return generate(state, random, pos);
    }

    let positions = get_positions(state, modifier_index, random, pos);
    let mut generated = false;
    for next_pos in positions {
        if generate_with_modifiers(
            state,
            modifier_index + 1,
            modifier_count,
            random,
            next_pos,
            get_positions,
            generate,
        ) {
            generated = true;
        }
    }
    generated
}

pub enum PlacementModifier {
    BlockPredicateFilter(BlockFilterPlacementModifier),
    RarityFilter(RarityFilterPlacementModifier),
    SurfaceRelativeThresholdFilter(SurfaceThresholdFilterPlacementModifier),
    SurfaceWaterDepthFilter(SurfaceWaterDepthFilterPlacementModifier),
    Biome(BiomePlacementModifier),
    Count(CountPlacementModifier),
    NoiseBasedCount(NoiseBasedCountPlacementModifier),
    NoiseThresholdCount(NoiseThresholdCountPlacementModifier),
    CountOnEveryLayer(CountOnEveryLayerPlacementModifier),
    EnvironmentScan(EnvironmentScanPlacementModifier),
    Heightmap(HeightmapPlacementModifier),
    HeightRange(HeightRangePlacementModifier),
    InSquare(SquarePlacementModifier),
    RandomOffset(RandomOffsetPlacementModifier),
    Offset(OffsetPlacementModifier),
    FixedPlacement(Vec<BlockPos>),
}

impl PlacementModifier {
    #[expect(clippy::too_many_arguments)]
    pub fn get_positions<T: GenerationCache>(
        &self,
        chunk: &T,
        block_registry: &dyn WorldPortalExt,
        min_y: i8,
        height: u16,
        feature: pumpkin_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'_> {
        match self {
            Self::BlockPredicateFilter(modifier) => {
                modifier.get_positions(block_registry, chunk, feature, random, pos)
            }
            Self::RarityFilter(modifier) => {
                modifier.get_positions(block_registry, chunk, feature, random, pos)
            }
            Self::SurfaceRelativeThresholdFilter(modifier) => {
                modifier.get_positions(block_registry, chunk, feature, random, pos)
            }
            Self::SurfaceWaterDepthFilter(modifier) => {
                modifier.get_positions(block_registry, chunk, feature, random, pos)
            }
            Self::Biome(modifier) => {
                modifier.get_positions(block_registry, chunk, feature, random, pos)
            }
            Self::Count(modifier) => modifier.get_positions(random, pos),
            Self::NoiseBasedCount(modifier) => modifier.get_positions(random, pos),
            Self::NoiseThresholdCount(modifier) => modifier.get_positions(random, pos),
            Self::CountOnEveryLayer(modifier) => modifier.get_positions(random, chunk, pos),
            Self::EnvironmentScan(modifier) => modifier.get_positions(chunk, block_registry, pos),
            Self::Heightmap(modifier) => modifier.get_positions(chunk, min_y, height, random, pos),
            Self::HeightRange(modifier) => modifier.get_positions(min_y, height, random, pos),
            Self::InSquare(_) => SquarePlacementModifier::get_positions(random, pos),
            Self::RandomOffset(modifier) => modifier.get_positions(random, pos),
            Self::Offset(modifier) => modifier.get_positions(random, pos),
            Self::FixedPlacement(positions) => PlacementPositions::Slice(positions.iter()),
        }
    }
}

pub struct NoiseBasedCountPlacementModifier {
    pub to_count_ratio: i32,
    pub factor: f64,
    pub offset: f64,
}

impl CountPlacementModifierBase for NoiseBasedCountPlacementModifier {
    fn get_count(&self, _random: &mut RandomGenerator, pos: BlockPos) -> i32 {
        let noise = FOLIAGE_NOISE.sample(
            pos.0.x as f64 / self.factor,
            pos.0.z as f64 / self.factor,
            false,
        );
        ((noise + self.offset) * self.to_count_ratio as f64).ceil() as i32
    }
}

pub struct NoiseThresholdCountPlacementModifier {
    pub noise_level: f64,
    pub below_noise: i32,
    pub above_noise: i32,
}

impl CountPlacementModifierBase for NoiseThresholdCountPlacementModifier {
    fn get_count(&self, _random: &mut RandomGenerator, pos: BlockPos) -> i32 {
        let noise = FOLIAGE_NOISE.sample(pos.0.x as f64 / 200.0, pos.0.z as f64 / 200.0, false);
        if noise < self.noise_level {
            self.below_noise
        } else {
            self.above_noise
        }
    }
}

pub struct EnvironmentScanPlacementModifier {
    pub direction_of_search: BlockDirection,
    pub target_condition: BlockPredicate,
    pub allowed_search_condition: Option<BlockPredicate>,
    pub max_steps: i32,
}

impl EnvironmentScanPlacementModifier {
    pub fn get_positions<T: GenerationCache>(
        &self,
        chunk: &T,
        block_registry: &dyn WorldPortalExt,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let allowed_search_condition = self
            .allowed_search_condition
            .as_ref()
            .unwrap_or(&BlockPredicate::AlwaysTrue);

        if !allowed_search_condition.test(block_registry, chunk, &pos) {
            return PlacementPositions::Empty;
        }
        let mut pos = pos;
        for _ in 0..self.max_steps {
            if self.target_condition.test(block_registry, chunk, &pos) {
                return PlacementPositions::once(pos);
            }
            pos = pos.offset(self.direction_of_search.to_offset());

            if chunk.out_of_height(pos.0.y as i16) {
                return PlacementPositions::Empty;
            }

            if !allowed_search_condition.test(block_registry, chunk, &pos) {
                break;
            }
        }
        if self.target_condition.test(block_registry, chunk, &pos) {
            return PlacementPositions::once(pos);
        }

        PlacementPositions::Empty
    }
}

pub struct RandomOffsetPlacementModifier {
    pub xz_spread: IntProvider,
    pub y_spread: IntProvider,
}

impl RandomOffsetPlacementModifier {
    pub fn get_positions(
        &self,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let x = pos.0.x + self.xz_spread.get(random);
        let y = pos.0.y + self.y_spread.get(random);
        let z = pos.0.z + self.xz_spread.get(random);
        PlacementPositions::once(BlockPos(Vector3::new(x, y, z)))
    }
}

pub struct OffsetPlacementModifier {
    pub x: IntProvider,
    pub y: IntProvider,
    pub z: IntProvider,
}

impl OffsetPlacementModifier {
    pub fn get_positions(
        &self,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let x = pos.0.x + self.x.get(random);
        let y = pos.0.y + self.y.get(random);
        let z = pos.0.z + self.z.get(random);
        PlacementPositions::once(BlockPos(Vector3::new(x, y, z)))
    }
}

pub struct CountOnEveryLayerPlacementModifier {
    pub count: IntProvider,
}

impl CountOnEveryLayerPlacementModifier {
    pub fn get_positions<T: GenerationCache>(
        &self,
        random: &mut RandomGenerator,
        chunk: &T,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let mut positions = Vec::new(); // Using a Vec to collect results, analogous to Stream.builder()
        let mut i = 0; // Represents the 'targetY' in findPos
        let mut bl;

        loop {
            bl = false;
            for _j in 0..self.count.get(random) {
                let x = random.next_bounded_i32(16) + pos.0.x;
                let z = random.next_bounded_i32(16) + pos.0.z;
                let y = chunk.top_motion_blocking_block_height_exclusive(x, z);

                let n = Self::find_pos(chunk, x, y, z, i);

                if n == i32::MAX {
                    continue;
                }
                positions.push(BlockPos::new(x, n, z));
                bl = true;
            }
            i += 1;
            if !bl {
                break;
            }
        }
        PlacementPositions::Vec(positions.into_iter())
    }

    fn find_pos<T: GenerationCache>(chunk: &T, x: i32, y: i32, z: i32, target_y: i32) -> i32 {
        let mut mutable_pos = BlockPos::new(x, y, z);
        let mut found_count = 0;
        let mut current_block_state = GenerationCache::get_block_state(chunk, &mutable_pos.0);

        for j in (chunk.bottom_y() as i32 + 1..=y).rev() {
            mutable_pos.0.y = j - 1;
            let next_block_state = GenerationCache::get_block_state(chunk, &mutable_pos.0);

            if !Self::blocks_spawn(next_block_state)
                && Self::blocks_spawn(current_block_state)
                && next_block_state.to_block_id() != Block::BEDROCK
            {
                if found_count == target_y {
                    return mutable_pos.0.y + 1;
                }
                found_count += 1;
            }
            current_block_state = next_block_state;
        }
        i32::MAX
    }

    fn blocks_spawn(state: BlockStateId) -> bool {
        let block = state.to_block_id();
        is_air(state) || block == Block::WATER || block == Block::LAVA
    }
}

pub struct BlockFilterPlacementModifier {
    pub predicate: BlockPredicate,
}

impl ConditionalPlacementModifier for BlockFilterPlacementModifier {
    fn should_place<T: GenerationCache>(
        &self,
        block_registry: &dyn WorldPortalExt,
        _feature: pumpkin_data::placed_feature::PlacedFeature,
        chunk: &T,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        self.predicate.test(block_registry, chunk, &pos)
    }
}

pub struct SurfaceThresholdFilterPlacementModifier {
    pub heightmap: HeightMap,
    pub min_inclusive: Option<i32>,
    pub max_inclusive: Option<i32>,
}

impl ConditionalPlacementModifier for SurfaceThresholdFilterPlacementModifier {
    fn should_place<T: GenerationCache>(
        &self,
        _block_registry: &dyn WorldPortalExt,
        _feature: pumpkin_data::placed_feature::PlacedFeature,
        chunk: &T,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let y = chunk.get_top_y(&self.heightmap, pos.0.x, pos.0.z);
        let min = y.saturating_add(self.min_inclusive.unwrap_or(i32::MIN));
        let max = y.saturating_add(self.max_inclusive.unwrap_or(i32::MAX));
        min <= pos.0.y && pos.0.y <= max
    }
}

pub struct RarityFilterPlacementModifier {
    pub chance: u32,
}

impl ConditionalPlacementModifier for RarityFilterPlacementModifier {
    fn should_place<T: GenerationCache>(
        &self,
        _block_registry: &dyn WorldPortalExt,
        _feature: pumpkin_data::placed_feature::PlacedFeature,
        _chunk: &T,
        random: &mut RandomGenerator,
        _pos: BlockPos,
    ) -> bool {
        random.next_f32() < 1.0 / self.chance as f32
    }
}

pub struct SquarePlacementModifier;

impl SquarePlacementModifier {
    pub fn get_positions(
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let x = random.next_bounded_i32(16) + pos.0.x;
        let z = random.next_bounded_i32(16) + pos.0.z;
        PlacementPositions::once(BlockPos(Vector3::new(x, pos.0.y, z)))
    }
}

pub struct CountPlacementModifier {
    pub count: IntProvider,
}

impl CountPlacementModifierBase for CountPlacementModifier {
    fn get_count(&self, random: &mut RandomGenerator, _pos: BlockPos) -> i32 {
        self.count.get(random)
    }
}

pub struct SurfaceWaterDepthFilterPlacementModifier {
    pub max_water_depth: i32,
}

impl ConditionalPlacementModifier for SurfaceWaterDepthFilterPlacementModifier {
    fn should_place<T: GenerationCache>(
        &self,
        _block_registry: &dyn WorldPortalExt,
        _feature: pumpkin_data::placed_feature::PlacedFeature,
        chunk: &T,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let world_top = chunk.top_block_height_exclusive(pos.0.x, pos.0.z);
        let ocean = chunk.ocean_floor_height_exclusive(pos.0.x, pos.0.z);
        world_top - ocean <= self.max_water_depth
    }
}

pub struct BiomePlacementModifier;

impl ConditionalPlacementModifier for BiomePlacementModifier {
    fn should_place<T: GenerationCache>(
        &self,
        _block_registry: &dyn WorldPortalExt,
        this_feature: pumpkin_data::placed_feature::PlacedFeature,
        chunk: &T,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let biome_id = chunk
            .get_biome_for_terrain_gen(pos.0.x, pos.0.y, pos.0.z)
            .id;
        FEATURE_BIOME_MASKS
            .get(this_feature as usize)
            .is_some_and(|mask| (mask[(biome_id >> 6) as usize] & (1u64 << (biome_id & 63))) != 0)
    }
}

pub struct HeightRangePlacementModifier {
    pub height: HeightProvider,
}

impl HeightRangePlacementModifier {
    pub fn get_positions(
        &self,
        min_y: i8,
        height: u16,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let mut pos = pos;
        pos.0.y = self.height.get(random, min_y, height);
        PlacementPositions::once(pos)
    }
}

pub struct HeightmapPlacementModifier {
    pub heightmap: HeightMap,
}

impl HeightmapPlacementModifier {
    pub fn get_positions<T: GenerationCache>(
        &self,
        chunk: &T,
        min_y: i8,
        _height: u16,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let x = pos.0.x;
        let z = pos.0.z;
        let top = chunk.get_top_y(&self.heightmap, x, z);
        if top > min_y as i32 {
            return PlacementPositions::once(BlockPos(Vector3::new(x, top, z)));
        }
        PlacementPositions::Empty
    }
}

pub trait CountPlacementModifierBase {
    fn get_positions(
        &self,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        let count = self.get_count(random, pos).max(0); // Vanilla treats negative counts as 0, but `i32 as usize` in Rust would wrap.
        PlacementPositions::repeat_n(pos, count as usize)
    }

    fn get_count(&self, random: &mut RandomGenerator, pos: BlockPos) -> i32;
}

pub trait ConditionalPlacementModifier {
    fn get_positions<T: GenerationCache>(
        &self,
        block_registry: &dyn WorldPortalExt,
        chunk: &T,
        feature: pumpkin_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> PlacementPositions<'static> {
        if self.should_place(block_registry, feature, chunk, random, pos) {
            PlacementPositions::once(pos)
        } else {
            PlacementPositions::Empty
        }
    }

    fn should_place<T: GenerationCache>(
        &self,
        block_registry: &dyn WorldPortalExt,
        feature: pumpkin_data::placed_feature::PlacedFeature,
        chunk: &T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool;
}

// generated code is now placed alongside other codegen outputs
// in `src/generated` so it's easier to find when upgrading MC versions.
// the path is relative to this file (up two levels to reach `src`).

/// Returns all placed feature names for tab-completion in `/place feature`.
#[must_use]
pub const fn all_placed_feature_names() -> &'static [&'static str] {
    pumpkin_data::placed_feature::PlacedFeature::all_names()
}
include!("../../../../pumpkin-data/src/generated/placed_features_generated.rs");

#[cfg(test)]
mod tests {
    use pumpkin_util::random::xoroshiro128::Xoroshiro;

    use super::*;

    #[test]
    fn modifier_candidates_interleave_with_feature_rng() {
        let seed = 0x5EED_CAFEu64;
        let mut expected_random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(seed));
        let expected = vec![
            (expected_random.next_i32(), expected_random.next_i32()),
            (expected_random.next_i32(), expected_random.next_i32()),
        ];

        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(seed));
        let mut generated = Vec::new();
        let result = generate_with_modifiers(
            &mut generated,
            0,
            2,
            &mut random,
            BlockPos::new(0, 0, 0),
            &|_, modifier_index, random, pos| -> PlacementPositions<'static> {
                match modifier_index {
                    0 => PlacementPositions::repeat_n(pos, 2),
                    1 => PlacementPositions::once(BlockPos::new(random.next_i32(), 0, 0)),
                    _ => unreachable!(),
                }
            },
            &|generated, random, pos| {
                generated.push((pos.0.x, random.next_i32()));
                true
            },
        );

        assert!(result);
        assert_eq!(generated, expected);
    }
}
