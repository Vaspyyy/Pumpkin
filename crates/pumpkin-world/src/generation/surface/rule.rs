use std::cell::RefCell;

use pumpkin_data::{
    BlockState,
    chunk::Biome,
    material_rule::{
        ConditionMaterialRule, MaterialCondition, MaterialRule, NoiseThresholdMaterialCondition,
        OreVeinMaterialRule, SequenceMaterialRule,
    },
};
use pumpkin_util::math::vertical_surface_type::VerticalSurfaceType;

use super::{
    MaterialRuleContext, SurfaceMaterialCondition, find_prebaked_gradient_index,
    find_prebaked_noise_index, test_condition, test_noise_threshold,
    test_vertical_gradient_resolved,
};
use crate::{
    ProtoChunk, chunk_system::generation_cache::SurfaceBiomeNeighborhood,
    generation::noise::router::surface_height_sampler::SurfaceHeightEstimateSampler,
};

#[derive(Clone, Copy)]
enum CompiledCond {
    Biome(&'static [&'static Biome]),
    NoiseThreshold {
        sampler_idx: u8,
        min: f64,
        max: f64,
    },
    NoiseThresholdDynamic(&'static NoiseThresholdMaterialCondition),
    VerticalGradient {
        true_at: i32,
        false_at: i32,
        splitter_idx: Option<u8>,
        random_lo: u64,
        random_hi: u64,
    },
    YAbove {
        anchor_y: i32,
        surface_depth_multiplier: i32,
        add_stone_depth: bool,
    },
    Water {
        offset: i32,
        surface_depth_multiplier: i32,
        add_stone_depth: bool,
    },
    Temperature,
    Steep,
    Not(u16),
    Hole,
    AbovePreliminarySurface,
    StoneDepthFloor {
        offset: i32,
        add_surface_depth: bool,
        secondary_depth_range: i32,
    },
    StoneDepthCeiling {
        offset: i32,
        add_surface_depth: bool,
        secondary_depth_range: i32,
    },
}

enum CondCompileResult {
    AlwaysTrue,
    AlwaysFalse,
    Dynamic(u16),
}

#[derive(Clone, Copy)]
enum CompiledRuleNode {
    Block(&'static BlockState),
    Badlands,
    OreVein(&'static OreVeinMaterialRule),
    Sequence { start: u16, len: u16 },
    Condition { cond: u16, then_rule: u16 },
}

/// Pre-extracted `VerticalGradient -> Block` rule for the below-surface fast path.
#[derive(Clone, Copy)]
pub struct GradientBlockRule {
    pub true_at: i32,
    pub false_at: i32,
    pub splitter_idx: Option<u8>,
    pub random_lo: u64,
    pub random_hi: u64,
    pub state: &'static BlockState,
}

/// Flat, chunk-specialized surface rule compiled once per chunk against its
/// 3x3 biome neighborhood, active ore veins, and world height bounds.
#[derive(Default)]
pub struct CompiledSurfaceRule {
    nodes: Vec<CompiledRuleNode>,
    conds: Vec<CompiledCond>,
    seq_children: Vec<u16>,
    above_root: Option<u16>,
    below_root: Option<u16>,
    uses_preliminary_surface: bool,
    below_gradient_only: Vec<GradientBlockRule>,
    below_max_active_y: i32,
    use_below_gradient_fast_path: bool,
}

thread_local! {
    static COMPILED_RULE_SCRATCH: RefCell<CompiledSurfaceRule> = RefCell::new(CompiledSurfaceRule::default());
}

impl CompiledSurfaceRule {
    #[expect(clippy::too_many_arguments)]
    pub fn with_compiled<R>(
        rule: &'static MaterialRule,
        surface_biomes: &SurfaceBiomeNeighborhood,
        min_y: i8,
        height: u16,
        has_iron_vein: bool,
        has_copper_vein: bool,
        prebaked_noise_samplers: &[(
            usize,
            crate::generation::noise::perlin::DoublePerlinNoiseSampler,
        )],
        prebaked_gradient_splitters: &[(
            (u64, u64),
            pumpkin_util::random::xoroshiro128::XoroshiroSplitter,
        )],
        f: impl FnOnce(&Self) -> R,
    ) -> R {
        COMPILED_RULE_SCRATCH.with(|cell| {
            let mut compiled = cell.borrow_mut();
            compiled.compile(
                rule,
                surface_biomes,
                min_y,
                height,
                has_iron_vein,
                has_copper_vein,
                prebaked_noise_samplers,
                prebaked_gradient_splitters,
            );
            f(&compiled)
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn compile(
        &mut self,
        rule: &'static MaterialRule,
        surface_biomes: &SurfaceBiomeNeighborhood,
        min_y: i8,
        height: u16,
        has_iron_vein: bool,
        has_copper_vein: bool,
        prebaked_noise_samplers: &[(
            usize,
            crate::generation::noise::perlin::DoublePerlinNoiseSampler,
        )],
        prebaked_gradient_splitters: &[(
            (u64, u64),
            pumpkin_util::random::xoroshiro128::XoroshiroSplitter,
        )],
    ) {
        self.nodes.clear();
        self.conds.clear();
        self.seq_children.clear();
        self.below_gradient_only.clear();
        self.below_max_active_y = i32::MIN;
        self.use_below_gradient_fast_path = false;
        self.uses_preliminary_surface = false;

        self.above_root = self.compile_rule(
            rule,
            surface_biomes,
            min_y,
            height,
            has_iron_vein,
            has_copper_vein,
            Some(true),
            prebaked_noise_samplers,
            prebaked_gradient_splitters,
        );
        if self.uses_preliminary_surface {
            self.below_root = self.compile_rule(
                rule,
                surface_biomes,
                min_y,
                height,
                has_iron_vein,
                has_copper_vein,
                Some(false),
                prebaked_noise_samplers,
                prebaked_gradient_splitters,
            );
        } else {
            self.below_root = self.above_root;
        }
        match self.below_root {
            None => {
                self.use_below_gradient_fast_path = true;
            }
            Some(below_root) => {
                if self.try_extract_below_gradients(below_root) {
                    self.use_below_gradient_fast_path = true;
                }
            }
        }
    }

    fn try_extract_below_gradients(&mut self, node_idx: u16) -> bool {
        match self.nodes[usize::from(node_idx)] {
            CompiledRuleNode::Sequence { start, len } => {
                let start = usize::from(start);
                let end = start + usize::from(len);
                for i in start..end {
                    let child = self.seq_children[i];
                    if !self.try_extract_below_gradients(child) {
                        return false;
                    }
                }
                true
            }
            CompiledRuleNode::Condition { cond, then_rule } => {
                let CompiledCond::VerticalGradient {
                    true_at,
                    false_at,
                    splitter_idx,
                    random_lo,
                    random_hi,
                } = self.conds[usize::from(cond)]
                else {
                    return false;
                };
                if true_at > false_at {
                    return false;
                }
                let CompiledRuleNode::Block(state) = self.nodes[usize::from(then_rule)] else {
                    return false;
                };
                if state.is_air() || state.is_liquid() {
                    return false;
                }
                let active_top = true_at.max(false_at.saturating_sub(1));
                self.below_max_active_y = self.below_max_active_y.max(active_top);
                self.below_gradient_only.push(GradientBlockRule {
                    true_at,
                    false_at,
                    splitter_idx,
                    random_lo,
                    random_hi,
                    state,
                });
                true
            }
            _ => false,
        }
    }

    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::too_many_lines)]
    fn compile_cond(
        &mut self,
        cond: &'static MaterialCondition,
        surface_biomes: &SurfaceBiomeNeighborhood,
        min_y: i8,
        height: u16,
        above_preliminary: Option<bool>,
        prebaked_noise_samplers: &[(
            usize,
            crate::generation::noise::perlin::DoublePerlinNoiseSampler,
        )],
        prebaked_gradient_splitters: &[(
            (u64, u64),
            pumpkin_util::random::xoroshiro128::XoroshiroSplitter,
        )],
    ) -> CondCompileResult {
        let compiled = match cond {
            MaterialCondition::Biome(biome) => {
                if let Some(single_id) = surface_biomes.single_biome() {
                    return if biome.biome_is.iter().any(|b| b.id == single_id) {
                        CondCompileResult::AlwaysTrue
                    } else {
                        CondCompileResult::AlwaysFalse
                    };
                }
                if !biome
                    .biome_is
                    .iter()
                    .any(|b| surface_biomes.contains_biome(b.id))
                {
                    return CondCompileResult::AlwaysFalse;
                }
                CompiledCond::Biome(biome.biome_is)
            }
            MaterialCondition::NoiseThreshold(nt) => {
                find_prebaked_noise_index(prebaked_noise_samplers, nt.noise.id).map_or(
                    CompiledCond::NoiseThresholdDynamic(nt),
                    |idx| CompiledCond::NoiseThreshold {
                        sampler_idx: idx,
                        min: nt.min_threshold,
                        max: nt.max_threshold,
                    },
                )
            }
            MaterialCondition::VerticalGradient(vg) => {
                let true_at = vg.true_at_and_below.get_y(i16::from(min_y), height);
                let false_at = vg.false_at_and_above.get_y(i16::from(min_y), height);
                let splitter_idx = find_prebaked_gradient_index(
                    prebaked_gradient_splitters,
                    vg.random_lo,
                    vg.random_hi,
                );
                CompiledCond::VerticalGradient {
                    true_at,
                    false_at,
                    splitter_idx,
                    random_lo: vg.random_lo,
                    random_hi: vg.random_hi,
                }
            }
            MaterialCondition::YAbove(ay) => CompiledCond::YAbove {
                anchor_y: ay.anchor.get_y(i16::from(min_y), height),
                surface_depth_multiplier: ay.surface_depth_multiplier,
                add_stone_depth: ay.add_stone_depth,
            },
            MaterialCondition::Water(w) => CompiledCond::Water {
                offset: w.offset,
                surface_depth_multiplier: w.surface_depth_multiplier,
                add_stone_depth: w.add_stone_depth,
            },
            MaterialCondition::Temperature => CompiledCond::Temperature,
            MaterialCondition::Steep => CompiledCond::Steep,
            MaterialCondition::Not(not) => {
                return match self.compile_cond(
                    not.invert,
                    surface_biomes,
                    min_y,
                    height,
                    above_preliminary,
                    prebaked_noise_samplers,
                    prebaked_gradient_splitters,
                ) {
                    CondCompileResult::AlwaysTrue => CondCompileResult::AlwaysFalse,
                    CondCompileResult::AlwaysFalse => CondCompileResult::AlwaysTrue,
                    CondCompileResult::Dynamic(inner) => {
                        if let CompiledCond::Not(inner_inner) = self.conds[usize::from(inner)] {
                            CondCompileResult::Dynamic(inner_inner)
                        } else {
                            let idx = self.conds.len() as u16;
                            self.conds.push(CompiledCond::Not(inner));
                            CondCompileResult::Dynamic(idx)
                        }
                    }
                };
            }
            MaterialCondition::Hole(_) => CompiledCond::Hole,
            MaterialCondition::AbovePreliminarySurface(_) => {
                self.uses_preliminary_surface = true;
                match above_preliminary {
                    Some(true) => return CondCompileResult::AlwaysTrue,
                    Some(false) => return CondCompileResult::AlwaysFalse,
                    None => CompiledCond::AbovePreliminarySurface,
                }
            }
            MaterialCondition::StoneDepth(sd) => match sd.surface_type {
                VerticalSurfaceType::Floor => CompiledCond::StoneDepthFloor {
                    offset: sd.offset,
                    add_surface_depth: sd.add_surface_depth,
                    secondary_depth_range: sd.secondary_depth_range,
                },
                VerticalSurfaceType::Ceiling => CompiledCond::StoneDepthCeiling {
                    offset: sd.offset,
                    add_surface_depth: sd.add_surface_depth,
                    secondary_depth_range: sd.secondary_depth_range,
                },
            },
        };
        let idx = self.conds.len() as u16;
        self.conds.push(compiled);
        CondCompileResult::Dynamic(idx)
    }

    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::too_many_lines)]
    fn compile_rule(
        &mut self,
        rule: &'static MaterialRule,
        surface_biomes: &SurfaceBiomeNeighborhood,
        min_y: i8,
        height: u16,
        has_iron_vein: bool,
        has_copper_vein: bool,
        above_preliminary: Option<bool>,
        prebaked_noise_samplers: &[(
            usize,
            crate::generation::noise::perlin::DoublePerlinNoiseSampler,
        )],
        prebaked_gradient_splitters: &[(
            (u64, u64),
            pumpkin_util::random::xoroshiro128::XoroshiroSplitter,
        )],
    ) -> Option<u16> {
        match rule {
            MaterialRule::Block(block) => {
                let idx = self.nodes.len() as u16;
                self.nodes.push(CompiledRuleNode::Block(block.result_state));
                Some(idx)
            }
            MaterialRule::Badlands(_) => {
                let idx = self.nodes.len() as u16;
                self.nodes.push(CompiledRuleNode::Badlands);
                Some(idx)
            }
            MaterialRule::OreVein(ore_vein) => {
                if (ore_vein.is_iron && !has_iron_vein) || (!ore_vein.is_iron && !has_copper_vein) {
                    return None;
                }
                let idx = self.nodes.len() as u16;
                self.nodes.push(CompiledRuleNode::OreVein(ore_vein));
                Some(idx)
            }
            MaterialRule::Condition(cond) => {
                match self.compile_cond(
                    &cond.if_true,
                    surface_biomes,
                    min_y,
                    height,
                    above_preliminary,
                    prebaked_noise_samplers,
                    prebaked_gradient_splitters,
                ) {
                    CondCompileResult::AlwaysFalse => None,
                    CondCompileResult::AlwaysTrue => self.compile_rule(
                        cond.then_run,
                        surface_biomes,
                        min_y,
                        height,
                        has_iron_vein,
                        has_copper_vein,
                        above_preliminary,
                        prebaked_noise_samplers,
                        prebaked_gradient_splitters,
                    ),
                    CondCompileResult::Dynamic(cond_idx) => {
                        let then_rule = self.compile_rule(
                            cond.then_run,
                            surface_biomes,
                            min_y,
                            height,
                            has_iron_vein,
                            has_copper_vein,
                            above_preliminary,
                            prebaked_noise_samplers,
                            prebaked_gradient_splitters,
                        )?;
                        let idx = self.nodes.len() as u16;
                        self.nodes.push(CompiledRuleNode::Condition {
                            cond: cond_idx,
                            then_rule,
                        });
                        Some(idx)
                    }
                }
            }
            MaterialRule::Sequence(seq) => {
                let mut children_stack = [0u16; 16];
                let mut children_heap = Vec::new();
                let mut count = 0usize;
                for child in seq.sequence {
                    if let Some(child_idx) = self.compile_rule(
                        child,
                        surface_biomes,
                        min_y,
                        height,
                        has_iron_vein,
                        has_copper_vein,
                        above_preliminary,
                        prebaked_noise_samplers,
                        prebaked_gradient_splitters,
                    ) {
                        let is_total = matches!(
                            self.nodes[usize::from(child_idx)],
                            CompiledRuleNode::Block(_) | CompiledRuleNode::Badlands
                        );
                        if count < children_stack.len() && children_heap.is_empty() {
                            children_stack[count] = child_idx;
                        } else {
                            if children_heap.is_empty() {
                                children_heap.extend_from_slice(&children_stack[..count]);
                            }
                            children_heap.push(child_idx);
                        }
                        count += 1;
                        if is_total {
                            break;
                        }
                    }
                }
                if count == 0 {
                    return None;
                }
                if count == 1 {
                    return Some(if children_heap.is_empty() {
                        children_stack[0]
                    } else {
                        children_heap[0]
                    });
                }
                let start = self.seq_children.len() as u16;
                if children_heap.is_empty() {
                    self.seq_children
                        .extend_from_slice(&children_stack[..count]);
                } else {
                    self.seq_children.extend_from_slice(&children_heap);
                }
                let idx = self.nodes.len() as u16;
                self.nodes.push(CompiledRuleNode::Sequence {
                    start,
                    len: count as u16,
                });
                Some(idx)
            }
        }
    }

    #[inline]
    #[must_use]
    pub const fn uses_preliminary_surface(&self) -> bool {
        self.uses_preliminary_surface
    }

    #[inline]
    #[must_use]
    pub fn below_gradient_fast_path(&self) -> Option<(&[GradientBlockRule], i32)> {
        self.use_below_gradient_fast_path
            .then_some((self.below_gradient_only.as_slice(), self.below_max_active_y))
    }

    #[inline]
    pub fn try_apply_above(
        &self,
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        let root = self.above_root?;
        self.eval_rule(root, chunk, context, surface_height_estimate_sampler)
    }

    #[inline]
    pub fn try_apply_below(
        &self,
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        let root = self.below_root?;
        self.eval_rule(root, chunk, context, surface_height_estimate_sampler)
    }

    #[inline]
    pub fn try_apply(
        &self,
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        if !self.uses_preliminary_surface
            || SurfaceMaterialCondition::test(context, surface_height_estimate_sampler)
        {
            self.try_apply_above(chunk, context, surface_height_estimate_sampler)
        } else {
            self.try_apply_below(chunk, context, surface_height_estimate_sampler)
        }
    }

    #[inline]
    #[expect(clippy::too_many_lines)]
    fn eval_cond(
        &self,
        cond_idx: u16,
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> bool {
        match self.conds[usize::from(cond_idx)] {
            CompiledCond::Biome(biome_is) => {
                let current = context.get_biome(chunk);
                biome_is.contains(&current)
            }
            CompiledCond::NoiseThreshold {
                sampler_idx,
                min,
                max,
            } => {
                let value = context.sample_prebaked_noise(usize::from(sampler_idx));
                value >= min && value <= max
            }
            CompiledCond::NoiseThresholdDynamic(nt) => test_noise_threshold(nt, context),
            CompiledCond::VerticalGradient {
                true_at,
                false_at,
                splitter_idx,
                random_lo,
                random_hi,
            } => test_vertical_gradient_resolved(
                true_at,
                false_at,
                splitter_idx,
                random_lo,
                random_hi,
                context,
            ),
            CompiledCond::YAbove {
                anchor_y,
                surface_depth_multiplier,
                add_stone_depth,
            } => {
                context.block_pos_y
                    + if add_stone_depth {
                        context.stone_depth_above
                    } else {
                        0
                    }
                    >= anchor_y + context.run_depth * surface_depth_multiplier
            }
            CompiledCond::Water {
                offset,
                surface_depth_multiplier,
                add_stone_depth,
            } => {
                context.fluid_height == i32::MIN
                    || context.block_pos_y
                        + (if add_stone_depth {
                            context.stone_depth_above
                        } else {
                            0
                        })
                        >= context.fluid_height
                            + offset
                            + context.run_depth * surface_depth_multiplier
            }
            CompiledCond::Temperature => {
                let biome = context.get_biome(chunk);
                let temperature = biome.weather.compute_temperature(
                    context.block_pos_x as f64,
                    context.block_pos_y,
                    context.block_pos_z as f64,
                    context.sea_level,
                );
                temperature < 0.15f32
            }
            CompiledCond::Steep => context.get_steep(chunk),
            CompiledCond::Not(inner) => {
                !self.eval_cond(inner, chunk, context, surface_height_estimate_sampler)
            }
            CompiledCond::Hole => context.run_depth <= 0,
            CompiledCond::AbovePreliminarySurface => {
                SurfaceMaterialCondition::test(context, surface_height_estimate_sampler)
            }
            CompiledCond::StoneDepthFloor {
                offset,
                add_surface_depth,
                secondary_depth_range,
            } => {
                let depth = if add_surface_depth {
                    context.run_depth
                } else {
                    0
                };
                let depth_range = if secondary_depth_range == 0 {
                    0
                } else {
                    let sec = f64::from(context.get_secondary_depth());
                    (f64::midpoint(sec, 1.0) * f64::from(secondary_depth_range)) as i32
                };
                context.stone_depth_above <= 1 + offset + depth + depth_range
            }
            CompiledCond::StoneDepthCeiling {
                offset,
                add_surface_depth,
                secondary_depth_range,
            } => {
                let stone_depth = context.get_stone_depth_below(chunk);
                let depth = if add_surface_depth {
                    context.run_depth
                } else {
                    0
                };
                let depth_range = if secondary_depth_range == 0 {
                    0
                } else {
                    let sec = f64::from(context.get_secondary_depth());
                    (f64::midpoint(sec, 1.0) * f64::from(secondary_depth_range)) as i32
                };
                stone_depth <= 1 + offset + depth + depth_range
            }
        }
    }

    fn eval_rule(
        &self,
        node_idx: u16,
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        match self.nodes[usize::from(node_idx)] {
            CompiledRuleNode::Block(state) => Some(state),
            CompiledRuleNode::Badlands => Some(BadLandsMaterialRule::try_apply(context)),
            CompiledRuleNode::OreVein(ore_vein) => context.try_apply_ore_vein(ore_vein),
            CompiledRuleNode::Sequence { start, len } => {
                let start = usize::from(start);
                let end = start + usize::from(len);
                for &child in &self.seq_children[start..end] {
                    if let Some(state) =
                        self.eval_rule(child, chunk, context, surface_height_estimate_sampler)
                    {
                        return Some(state);
                    }
                }
                None
            }
            CompiledRuleNode::Condition { cond, then_rule } => {
                if self.eval_cond(cond, chunk, context, surface_height_estimate_sampler) {
                    self.eval_rule(then_rule, chunk, context, surface_height_estimate_sampler)
                } else {
                    None
                }
            }
        }
    }
}

pub fn try_apply_material_rule(
    rule: &MaterialRule,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> Option<&'static BlockState> {
    match rule {
        MaterialRule::Badlands(_badlands) => Some(BadLandsMaterialRule::try_apply(context)),
        MaterialRule::Block(block) => Some(BlockMaterialRule::try_apply(block.result_state)),
        MaterialRule::Sequence(sequence) => {
            try_apply_sequence(sequence, chunk, context, surface_height_estimate_sampler)
        }
        MaterialRule::Condition(condition) => {
            try_apply_condition(condition, chunk, context, surface_height_estimate_sampler)
        }
        MaterialRule::OreVein(ore_vein) => context.try_apply_ore_vein(ore_vein),
    }
}

pub struct BadLandsMaterialRule;

impl BadLandsMaterialRule {
    pub fn try_apply(context: &mut MaterialRuleContext) -> &'static BlockState {
        context.terrain_builder.get_terracotta_block(
            context.block_pos_x,
            context.block_pos_y,
            context.block_pos_z,
        )
    }
}

pub struct BlockMaterialRule;

impl BlockMaterialRule {
    pub const fn try_apply(state: &'static BlockState) -> &'static BlockState {
        state
    }
}

pub fn try_apply_sequence(
    rule: &SequenceMaterialRule,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> Option<&'static BlockState> {
    for seq in rule.sequence {
        if let Some(state) =
            try_apply_material_rule(seq, chunk, context, surface_height_estimate_sampler)
        {
            return Some(state);
        }
    }
    None
}

pub fn try_apply_condition(
    rule: &ConditionMaterialRule,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> Option<&'static BlockState> {
    if test_condition(
        &rule.if_true,
        chunk,
        context,
        surface_height_estimate_sampler,
    ) {
        return try_apply_material_rule(
            rule.then_run,
            chunk,
            context,
            surface_height_estimate_sampler,
        );
    }
    None
}
