use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use pumpkin_data::chunk::Biome;
use pumpkin_data::placed_feature::PlacedFeature;

// The order of biomes in this array is used by FeatureSorter to break ties between otherwise independent features.
const OVERWORLD_BIOMES: &[&Biome] = &[
    &Biome::MUSHROOM_FIELDS,
    &Biome::DEEP_FROZEN_OCEAN,
    &Biome::FROZEN_OCEAN,
    &Biome::DEEP_COLD_OCEAN,
    &Biome::COLD_OCEAN,
    &Biome::DEEP_OCEAN,
    &Biome::OCEAN,
    &Biome::DEEP_LUKEWARM_OCEAN,
    &Biome::LUKEWARM_OCEAN,
    &Biome::WARM_OCEAN,
    &Biome::STONY_SHORE,
    &Biome::SWAMP,
    &Biome::MANGROVE_SWAMP,
    &Biome::SNOWY_SLOPES,
    &Biome::SNOWY_PLAINS,
    &Biome::SNOWY_BEACH,
    &Biome::WINDSWEPT_GRAVELLY_HILLS,
    &Biome::GROVE,
    &Biome::WINDSWEPT_HILLS,
    &Biome::SNOWY_TAIGA,
    &Biome::WINDSWEPT_FOREST,
    &Biome::TAIGA,
    &Biome::PLAINS,
    &Biome::MEADOW,
    &Biome::BEACH,
    &Biome::FOREST,
    &Biome::OLD_GROWTH_SPRUCE_TAIGA,
    &Biome::FLOWER_FOREST,
    &Biome::BIRCH_FOREST,
    &Biome::DARK_FOREST,
    &Biome::PALE_GARDEN,
    &Biome::SAVANNA_PLATEAU,
    &Biome::SAVANNA,
    &Biome::JUNGLE,
    &Biome::BADLANDS,
    &Biome::DESERT,
    &Biome::WOODED_BADLANDS,
    &Biome::JAGGED_PEAKS,
    &Biome::STONY_PEAKS,
    &Biome::FROZEN_RIVER,
    &Biome::RIVER,
    &Biome::ICE_SPIKES,
    &Biome::DAPPLED_FOREST,
    &Biome::OLD_GROWTH_PINE_TAIGA,
    &Biome::SUNFLOWER_PLAINS,
    &Biome::OLD_GROWTH_BIRCH_FOREST,
    &Biome::SPARSE_JUNGLE,
    &Biome::BAMBOO_JUNGLE,
    &Biome::ERODED_BADLANDS,
    &Biome::WINDSWEPT_SAVANNA,
    &Biome::CHERRY_GROVE,
    &Biome::FROZEN_PEAKS,
    &Biome::DRIPSTONE_CAVES,
    &Biome::LUSH_CAVES,
    &Biome::SULFUR_CAVES,
    &Biome::DEEP_DARK,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FeatureData {
    step: usize,
    encounter_index: usize,
    feature: PlacedFeature,
}

impl Ord for FeatureData {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.step, self.encounter_index, self.feature).cmp(&(
            other.step,
            other.encounter_index,
            other.feature,
        ))
    }
}

impl PartialOrd for FeatureData {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

const NETHER_BIOMES: &[&Biome] = &[
    &Biome::NETHER_WASTES,
    &Biome::SOUL_SAND_VALLEY,
    &Biome::CRIMSON_FOREST,
    &Biome::WARPED_FOREST,
    &Biome::BASALT_DELTAS,
];

const END_BIOMES: &[&Biome] = &[
    &Biome::THE_END,
    &Biome::END_HIGHLANDS,
    &Biome::END_MIDLANDS,
    &Biome::SMALL_END_ISLANDS,
    &Biome::END_BARRENS,
];

const STEP_MASK_WORDS: usize = 4;

struct DimensionFeatureTable {
    biome_mask: [u64; 4],
    features_per_step: Vec<Vec<PlacedFeature>>,
    /// Per `(biome_id, step)` bitset of active indices inside `features_per_step[step]`.
    biome_step_masks: Box<[[[u64; STEP_MASK_WORDS]; 11]]>,
}

impl DimensionFeatureTable {
    fn build(biomes: &[&Biome]) -> Self {
        let features_per_step = sort_features_per_step(biomes);
        let mut biome_mask = [0u64; 4];
        let mut biome_step_masks = vec![[[0u64; STEP_MASK_WORDS]; 11]; 256].into_boxed_slice();
        for biome in biomes {
            let id = biome.id;
            biome_mask[(id >> 6) as usize] |= 1u64 << (id & 63);
            for (step, step_features) in features_per_step.iter().enumerate().take(11) {
                let Some(biome_feats) = biome.features.get(step) else {
                    continue;
                };
                for (global_idx, &feat) in step_features.iter().enumerate() {
                    if biome_feats.contains(&feat) {
                        let word = global_idx >> 6;
                        debug_assert!(word < STEP_MASK_WORDS);
                        if word < STEP_MASK_WORDS {
                            biome_step_masks[id as usize][step][word] |= 1u64 << (global_idx & 63);
                        }
                    }
                }
            }
        }
        Self {
            biome_mask,
            features_per_step,
            biome_step_masks,
        }
    }

    #[inline]
    const fn intersects_biomes(&self, biome_bits: &[u64; 4]) -> bool {
        (self.biome_mask[0] & biome_bits[0])
            | (self.biome_mask[1] & biome_bits[1])
            | (self.biome_mask[2] & biome_bits[2])
            | (self.biome_mask[3] & biome_bits[3])
            != 0
    }

    #[inline]
    fn for_each_selected(
        &self,
        biome_bits: &[u64; 4],
        step: usize,
        mut f: impl FnMut(usize, PlacedFeature),
    ) {
        let Some(step_features) = self.features_per_step.get(step) else {
            return;
        };
        if step >= 11 {
            return;
        }
        let mut combined = [0u64; STEP_MASK_WORDS];
        for (word_idx, (&bits, &allowed)) in
            biome_bits.iter().zip(self.biome_mask.iter()).enumerate()
        {
            let mut active = bits & allowed;
            while active != 0 {
                let bit = active.trailing_zeros() as usize;
                let biome_id = (word_idx << 6) + bit;
                let m = &self.biome_step_masks[biome_id][step];
                for w in 0..STEP_MASK_WORDS {
                    combined[w] |= m[w];
                }
                active &= active - 1;
            }
        }
        for (w, &mut_word) in combined.iter().enumerate() {
            let mut bits = mut_word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let global_idx = (w << 6) + bit;
                if let Some(&feat) = step_features.get(global_idx) {
                    f(global_idx, feat);
                }
                bits &= bits - 1;
            }
        }
    }
}

static OVERWORLD_TABLE: LazyLock<DimensionFeatureTable> =
    LazyLock::new(|| DimensionFeatureTable::build(OVERWORLD_BIOMES));
static NETHER_TABLE: LazyLock<DimensionFeatureTable> =
    LazyLock::new(|| DimensionFeatureTable::build(NETHER_BIOMES));
static END_TABLE: LazyLock<DimensionFeatureTable> =
    LazyLock::new(|| DimensionFeatureTable::build(END_BIOMES));

#[inline]
pub fn for_each_selected_feature(
    biome_bits: &[u64; 4],
    step: usize,
    f: impl FnMut(usize, PlacedFeature),
) {
    let table = if NETHER_TABLE.intersects_biomes(biome_bits) {
        &*NETHER_TABLE
    } else if END_TABLE.intersects_biomes(biome_bits) {
        &*END_TABLE
    } else {
        &*OVERWORLD_TABLE
    };
    table.for_each_selected(biome_bits, step, f);
}

#[must_use]
pub fn select_features(biome_ids: &[u8], step: usize) -> Vec<(usize, PlacedFeature)> {
    let mut biome_bits = [0u64; 4];
    for &id in biome_ids {
        biome_bits[(id >> 6) as usize] |= 1u64 << (id & 63);
    }
    let mut result = Vec::new();
    for_each_selected_feature(&biome_bits, step, |idx, feat| result.push((idx, feat)));
    result
}

fn sort_features_per_step(biomes: &[&Biome]) -> Vec<Vec<PlacedFeature>> {
    let mut feature_indices = HashMap::new();
    let mut edges: BTreeMap<FeatureData, BTreeSet<FeatureData>> = BTreeMap::new();
    let mut max_steps = 0;

    for biome in biomes {
        max_steps = max_steps.max(biome.features.len());
        let mut biome_features = Vec::new();

        for (step, features) in biome.features.iter().enumerate() {
            for &feature in *features {
                let next_index = feature_indices.len();
                let encounter_index = *feature_indices.entry(feature).or_insert(next_index);
                let data = FeatureData {
                    step,
                    encounter_index,
                    feature,
                };
                edges.entry(data).or_default();
                biome_features.push(data);
            }
        }

        for pair in biome_features.windows(2) {
            edges.entry(pair[0]).or_default().insert(pair[1]);
        }
    }

    let mut discovered = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    let mut sorted = Vec::with_capacity(edges.len());
    for &feature in edges.keys() {
        visit_feature(feature, &edges, &mut discovered, &mut visiting, &mut sorted);
    }
    sorted.reverse();

    let mut per_step = vec![Vec::new(); max_steps];
    for feature in sorted {
        per_step[feature.step].push(feature.feature);
    }
    per_step
}

fn visit_feature(
    feature: FeatureData,
    edges: &BTreeMap<FeatureData, BTreeSet<FeatureData>>,
    discovered: &mut BTreeSet<FeatureData>,
    visiting: &mut BTreeSet<FeatureData>,
    sorted: &mut Vec<FeatureData>,
) {
    if discovered.contains(&feature) {
        return;
    }
    assert!(
        visiting.insert(feature),
        "feature order cycle contains {feature:?}"
    );
    if let Some(next_features) = edges.get(&feature) {
        for &next in next_features {
            visit_feature(next, edges, discovered, visiting, sorted);
        }
    }
    visiting.remove(&feature);
    discovered.insert(feature);
    sorted.push(feature);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_grass_uses_vanilla_global_feature_index() {
        let step = &OVERWORLD_TABLE.features_per_step[9];
        assert_eq!(
            step.iter()
                .position(|feature| *feature == PlacedFeature::PatchDryGrassDesert),
            Some(72)
        );
        assert_eq!(
            step.iter()
                .position(|feature| *feature == PlacedFeature::PatchDryGrassBadlands),
            Some(74)
        );
        assert_eq!(
            step.iter()
                .position(|feature| *feature == PlacedFeature::TreesJungle),
            Some(10)
        );
    }

    #[test]
    fn biome_selection_keeps_global_indices_and_order() {
        let selected = select_features(&[Biome::SAVANNA.id, Biome::DESERT.id], 9);
        assert!(selected.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(selected.contains(&(72, PlacedFeature::PatchDryGrassDesert)));
        assert!(
            !selected
                .iter()
                .any(|(_, feature)| { *feature == PlacedFeature::PatchDryGrassBadlands })
        );

        let savanna_grass = selected
            .iter()
            .find(|(_, feature)| *feature == PlacedFeature::PatchGrassSavanna)
            .expect("savanna grass must be selected");
        assert_eq!(savanna_grass.0, 15);
    }

    #[test]
    fn selection_deduplicates_biomes_from_neighbor_chunks() {
        let once = select_features(&[Biome::DESERT.id], 9);
        let repeated = select_features(&[Biome::DESERT.id, Biome::DESERT.id, Biome::DESERT.id], 9);
        assert_eq!(once, repeated);
    }

    #[test]
    fn non_overworld_selection_preserves_local_indexing() {
        let selected = select_features(&[Biome::NETHER_WASTES.id], 9);
        assert!(!selected.is_empty());
        assert!(
            selected
                .iter()
                .enumerate()
                .all(|(index, (feature_index, _))| index == *feature_index)
        );
    }
}
