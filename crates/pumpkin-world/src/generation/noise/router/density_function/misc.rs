use std::sync::Arc;

use pumpkin_data::noise_router::{
    Axis, ClampedYGradientData, DistanceMetric, DistanceToPointData, GradientData, RangeChoiceData,
    Tiling,
};
use pumpkin_util::{
    math::{clamped_map, vector3::Vector3},
    noise::simplex::SimplexNoiseSampler,
    random::{RandomImpl, legacy_rand::LegacyRand},
};

use crate::generation::noise::router::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
    density_volume::{DensityBuffer, DensityVolume, SubBox},
};

use super::{NoiseFunctionComponentRange, StaticIndependentChunkNoiseFunctionComponentImpl};

pub struct EndIsland {
    sampler: Arc<SimplexNoiseSampler>,
}

impl EndIsland {
    pub fn new(seed: u64) -> Self {
        let mut rand = LegacyRand::from_seed(seed);
        rand.skip(17292);
        Self {
            sampler: Arc::new(SimplexNoiseSampler::new(&mut rand)),
        }
    }

    fn sample_2d(sampler: &SimplexNoiseSampler, x: i32, z: i32) -> f32 {
        let i = x / 2;
        let j = z / 2;
        let k = x % 2;
        let l = z % 2;

        let mut f = -100.0f32;

        for m in -12..=12 {
            for n in -12..=12 {
                let o = (i + m) as i64;
                let p = (j + n) as i64;

                if (o * o + p * p) > 4096 && (sampler.sample_2d(o as f64, p as f64) as f32) < -0.9 {
                    let island_size =
                        ((o as f32).abs() * 3439.0 + (p as f32).abs() * 147.0) % 13.0 + 9.0;
                    let xd = (k - m * 2) as f32;
                    let zd = (l - n * 2) as f32;
                    let new_doffs =
                        100.0 - (f64::from(xd * xd + zd * zd)).sqrt() as f32 * island_size;
                    let s = new_doffs.clamp(-100.0, 80.0);

                    f = f.max(s);
                }
            }
        }

        f
    }
}

// These values are hardcoded from java
impl NoiseFunctionComponentRange for EndIsland {
    #[inline]
    fn min(&self) -> f32 {
        -0.84375
    }

    #[inline]
    fn max(&self) -> f32 {
        0.5625
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for EndIsland {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        (Self::sample_2d(&self.sampler, pos.x / 8, pos.z / 8) - 8.0) / 128.0
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        for z in 0..volume.size_z {
            let block_z = volume.block_z(z);
            for x in 0..volume.size_x {
                let value = self.sample(&Vector3::new(volume.block_x(x), 0, block_z));
                let index = volume.index_unchecked(x, 0, z);
                buffer[index..index + volume.size_y].fill(value);
            }
        }
    }
}

pub struct IntervalSelect {
    pub input_index: usize,
    pub thresholds: &'static [f32],
    pub functions_indices: &'static [usize],
    min_value: f32,
    max_value: f32,
}

impl IntervalSelect {
    pub const fn new(
        input_index: usize,
        thresholds: &'static [f32],
        functions_indices: &'static [usize],
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            input_index,
            thresholds,
            functions_indices,
            min_value,
            max_value,
        }
    }
}

impl StaticChunkNoiseFunctionComponentImpl for IntervalSelect {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_val = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );

        let mut selected_index = self.thresholds.len();
        for (i, &threshold) in self.thresholds.iter().enumerate() {
            if input_val < threshold {
                selected_index = i;
                break;
            }
        }

        let func_index = self.functions_indices[selected_index];
        ChunkNoiseFunctionComponent::sample_from_stack(&mut component_stack[..=func_index], pos)
    }

    #[expect(clippy::too_many_lines)]
    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            buffer,
            volume,
        );
        let func_count = self.functions_indices.len();
        let mut boxes_stack = [SubBox::empty(); 8];
        let mut boxes_heap = Vec::new();
        let boxes: &mut [SubBox] = if func_count <= 8 {
            &mut boxes_stack[..func_count]
        } else {
            boxes_heap.resize(func_count, SubBox::empty());
            &mut boxes_heap
        };

        let total = buffer.len();
        let mut bucket_stack = [0u8; 2048];
        let mut bucket_heap = Vec::new();
        let buckets: &mut [u8] = if total <= 2048 {
            &mut bucket_stack[..total]
        } else {
            bucket_heap.resize(total, 0u8);
            &mut bucket_heap
        };

        let thresholds = self.thresholds;
        let default_bucket = thresholds.len();
        let mut index = 0usize;
        for z in 0..volume.size_z {
            for x in 0..volume.size_x {
                for y in 0..volume.size_y {
                    let v = buffer[index];
                    let mut selected = default_bucket;
                    for (i, &threshold) in thresholds.iter().enumerate() {
                        if v < threshold {
                            selected = i;
                            break;
                        }
                    }
                    buckets[index] = selected as u8;
                    boxes[selected].include(x, y, z);
                    index += 1;
                }
            }
        }

        for (bucket_idx, sub_box) in boxes.iter().enumerate() {
            if sub_box.count == 0 {
                continue;
            }
            let function_index = self.functions_indices[bucket_idx];
            if sub_box.count == total {
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=function_index],
                    buffer,
                    volume,
                );
                return;
            }
            if let Some(c) =
                ChunkNoiseFunctionComponent::constant_value_at(component_stack, function_index)
            {
                let b = bucket_idx as u8;
                for z in sub_box.min_z..=sub_box.max_z {
                    for x in sub_box.min_x..=sub_box.max_x {
                        let base = volume.index_unchecked(x, sub_box.min_y, z);
                        let len = sub_box.max_y - sub_box.min_y + 1;
                        for o in 0..len {
                            if buckets[base + o] == b {
                                buffer[base + o] = c;
                            }
                        }
                    }
                }
                continue;
            }
            let sub_vol = sub_box.sub_volume(volume);
            let b = bucket_idx as u8;
            if !volume.is_block_step() && sub_box.count <= 16 && sub_box.count * 3 < sub_vol.size()
            {
                for z in sub_box.min_z..=sub_box.max_z {
                    let block_z = volume.block_z(z);
                    for x in sub_box.min_x..=sub_box.max_x {
                        let block_x = volume.block_x(x);
                        let base = volume.index_unchecked(x, sub_box.min_y, z);
                        for y in sub_box.min_y..=sub_box.max_y {
                            let idx = base + (y - sub_box.min_y);
                            if buckets[idx] == b {
                                buffer[idx] = ChunkNoiseFunctionComponent::sample_from_stack(
                                    &mut component_stack[..=function_index],
                                    &Vector3::new(block_x, volume.block_y(y), block_z),
                                );
                            }
                        }
                    }
                }
                continue;
            }
            let mut sub_buf = DensityBuffer::acquire(&sub_vol);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=function_index],
                &mut sub_buf,
                &sub_vol,
            );
            let mut src = 0usize;
            for z in sub_box.min_z..=sub_box.max_z {
                for x in sub_box.min_x..=sub_box.max_x {
                    let dst_base = volume.index_unchecked(x, sub_box.min_y, z);
                    for o in 0..sub_vol.size_y {
                        if buckets[dst_base + o] == b {
                            buffer[dst_base + o] = sub_buf[src + o];
                        }
                    }
                    src += sub_vol.size_y;
                }
            }
        }
    }
}

impl NoiseFunctionComponentRange for IntervalSelect {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

pub struct ClampedYGradient {
    data: &'static ClampedYGradientData,
}

impl ClampedYGradient {
    pub const fn new(data: &'static ClampedYGradientData) -> Self {
        Self { data }
    }
}

impl NoiseFunctionComponentRange for ClampedYGradient {
    #[inline]
    fn min(&self) -> f32 {
        self.data.from_value.min(self.data.to_value)
    }

    #[inline]
    fn max(&self) -> f32 {
        self.data.from_value.max(self.data.to_value)
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for ClampedYGradient {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        clamped_map(
            pos.y as f32,
            self.data.from_y,
            self.data.to_y,
            self.data.from_value,
            self.data.to_value,
        )
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        for y in 0..volume.size_y {
            let value = clamped_map(
                volume.block_y(y) as f32,
                self.data.from_y,
                self.data.to_y,
                self.data.from_value,
                self.data.to_value,
            );
            for z in 0..volume.size_z {
                for x in 0..volume.size_x {
                    buffer[volume.index_unchecked(x, y, z)] = value;
                }
            }
        }
    }
}

pub struct Gradient {
    data: &'static GradientData,
}

impl Gradient {
    pub const fn new(data: &'static GradientData) -> Self {
        Self { data }
    }
}

impl NoiseFunctionComponentRange for Gradient {
    #[inline]
    fn min(&self) -> f32 {
        self.data.from_value.min(self.data.to_value)
    }

    #[inline]
    fn max(&self) -> f32 {
        self.data.from_value.max(self.data.to_value)
    }
}

impl Gradient {
    fn compute(&self, coordinate: i32) -> f32 {
        let coordinate_range = self.data.to_coordinate - self.data.from_coordinate;
        let coordinate_factor =
            (self.data.to_value - self.data.from_value) / (coordinate_range as f32);
        match self.data.tiling {
            Tiling::ClampToEdge => {
                let min_coordinate = self.data.from_coordinate.min(self.data.to_coordinate);
                let max_coordinate = self.data.from_coordinate.max(self.data.to_coordinate);
                let relative_coordinate =
                    coordinate.clamp(min_coordinate, max_coordinate) - self.data.from_coordinate;
                self.data.from_value + relative_coordinate as f32 * coordinate_factor
            }
            Tiling::Repeat => {
                let relative_coordinate = coordinate - self.data.from_coordinate;
                self.data.from_value
                    + relative_coordinate.rem_euclid(coordinate_range) as f32 * coordinate_factor
            }
            Tiling::MirroredRepeat => {
                let relative_coordinate = coordinate - self.data.from_coordinate;
                let tile_index = relative_coordinate.div_euclid(coordinate_range);
                let local_coordinate = relative_coordinate - tile_index * coordinate_range;
                if (tile_index & 1) == 0 {
                    self.data.from_value + local_coordinate as f32 * coordinate_factor
                } else {
                    self.data.from_value
                        + (coordinate_range - local_coordinate) as f32 * coordinate_factor
                }
            }
        }
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for Gradient {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        self.compute(match self.data.axis {
            Axis::X => pos.x,
            Axis::Y => pos.y,
            Axis::Z => pos.z,
        })
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        match self.data.axis {
            Axis::X => {
                for x in 0..volume.size_x {
                    let value = self.compute(volume.block_x(x));
                    for z in 0..volume.size_z {
                        let index = volume.index_unchecked(x, 0, z);
                        buffer[index..index + volume.size_y].fill(value);
                    }
                }
            }
            Axis::Y => {
                for y in 0..volume.size_y {
                    let value = self.compute(volume.block_y(y));
                    for z in 0..volume.size_z {
                        for x in 0..volume.size_x {
                            buffer[volume.index_unchecked(x, y, z)] = value;
                        }
                    }
                }
            }
            Axis::Z => {
                let slab = volume.size_x * volume.size_y;
                for z in 0..volume.size_z {
                    let value = self.compute(volume.block_z(z));
                    let index = volume.index_unchecked(0, 0, z);
                    buffer[index..index + slab].fill(value);
                }
            }
        }
    }
}

pub struct DistanceToPoint {
    data: &'static DistanceToPointData,
}

impl DistanceToPoint {
    pub const fn new(data: &'static DistanceToPointData) -> Self {
        Self { data }
    }
}

impl NoiseFunctionComponentRange for DistanceToPoint {
    #[inline]
    fn min(&self) -> f32 {
        0.0
    }

    #[inline]
    fn max(&self) -> f32 {
        f32::INFINITY
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for DistanceToPoint {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        let dx = (pos.x - self.data.point[0]) as f32;
        let dy = (pos.y - self.data.point[1]) as f32;
        let dz = (pos.z - self.data.point[2]) as f32;
        match self.data.metric {
            DistanceMetric::Euclidean => (dx * dx + dy * dy + dz * dz).sqrt(),
            DistanceMetric::EuclideanSquared => dx * dx + dy * dy + dz * dz,
            DistanceMetric::Manhattan => dx.abs() + dy.abs() + dz.abs(),
            DistanceMetric::Chebyshev => dx.abs().max(dy.abs()).max(dz.abs()),
        }
    }
}

pub struct Slice {
    pub(crate) input_index: usize,
    pub(crate) axis: Axis,
    pub(crate) coordinate: i32,
    min_value: f32,
    max_value: f32,
}

impl Slice {
    pub const fn new(
        input_index: usize,
        axis: Axis,
        coordinate: i32,
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            input_index,
            axis,
            coordinate,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for Slice {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Slice {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let slice_pos = match self.axis {
            Axis::X => Vector3::new(self.coordinate, pos.y, pos.z),
            Axis::Y => Vector3::new(pos.x, self.coordinate, pos.z),
            Axis::Z => Vector3::new(pos.x, pos.y, self.coordinate),
        };
        ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            &slice_pos,
        )
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let (input_volume, is_single_slice) = match self.axis {
            Axis::X => (
                DensityVolume::new(
                    1,
                    volume.size_y,
                    volume.size_z,
                    self.coordinate,
                    volume.min_block_y,
                    volume.min_block_z,
                    1,
                    volume.step_block_y,
                    volume.step_block_z,
                ),
                volume.size_x == 1,
            ),
            Axis::Y => (
                DensityVolume::new(
                    volume.size_x,
                    1,
                    volume.size_z,
                    volume.min_block_x,
                    self.coordinate,
                    volume.min_block_z,
                    volume.step_block_x,
                    1,
                    volume.step_block_z,
                ),
                volume.size_y == 1,
            ),
            Axis::Z => (
                DensityVolume::new(
                    volume.size_x,
                    volume.size_y,
                    1,
                    volume.min_block_x,
                    volume.min_block_y,
                    self.coordinate,
                    volume.step_block_x,
                    volume.step_block_y,
                    1,
                ),
                volume.size_z == 1,
            ),
        };
        if is_single_slice {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input_index],
                buffer,
                &input_volume,
            );
            return;
        }
        let mut input = DensityBuffer::acquire(&input_volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            &mut input,
            &input_volume,
        );
        match self.axis {
            Axis::X => {
                let mut index = 0;
                for z in 0..volume.size_z {
                    for _ in 0..volume.size_x {
                        for y in 0..volume.size_y {
                            buffer[index] = input[input_volume.index_unchecked(0, y, z)];
                            index += 1;
                        }
                    }
                }
            }
            Axis::Y => {
                for z in 0..volume.size_z {
                    for x in 0..volume.size_x {
                        let value = input[input_volume.index_unchecked(x, 0, z)];
                        let index = volume.index_unchecked(x, 0, z);
                        buffer[index..index + volume.size_y].fill(value);
                    }
                }
            }
            Axis::Z => {
                let slab = volume.size_x * volume.size_y;
                for z in 0..volume.size_z {
                    let index = volume.index_unchecked(0, 0, z);
                    buffer[index..index + slab].copy_from_slice(&input[..slab]);
                }
            }
        }
    }
}

pub struct RangeChoice {
    pub(crate) input_index: usize,
    pub(crate) when_in_index: usize,
    pub(crate) when_out_index: usize,
    pub(crate) data: &'static RangeChoiceData,
    min_value: f32,
    max_value: f32,
}

impl RangeChoice {
    pub const fn new(
        input_index: usize,
        when_in_index: usize,
        when_out_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static RangeChoiceData,
    ) -> Self {
        Self {
            input_index,
            when_in_index,
            when_out_index,
            data,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for RangeChoice {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

enum BranchEval {
    Identity,
    Constant(f32),
    SparsePoints,
    SubVolume(DensityVolume, DensityBuffer),
}

impl StaticChunkNoiseFunctionComponentImpl for RangeChoice {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_sample = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );

        if self.data.min_inclusive <= input_sample && input_sample < self.data.max_exclusive {
            ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.when_in_index],
                pos,
            )
        } else {
            ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.when_out_index],
                pos,
            )
        }
    }

    #[expect(clippy::too_many_lines)]
    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkGenNoiseRangeChoice);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            buffer,
            volume,
        );
        let min_inc = self.data.min_inclusive;
        let max_exc = self.data.max_exclusive;

        let mut in_box = SubBox::empty();
        let mut out_box = SubBox::empty();
        let mut index = 0usize;
        for z in 0..volume.size_z {
            for x in 0..volume.size_x {
                let mut col_in_lo = usize::MAX;
                let mut col_in_hi = 0usize;
                let mut col_in_hits = 0usize;
                let mut col_out_lo = usize::MAX;
                let mut col_out_hi = 0usize;
                let mut col_out_hits = 0usize;
                for y in 0..volume.size_y {
                    let v = buffer[index];
                    if min_inc <= v && v < max_exc {
                        if y < col_in_lo {
                            col_in_lo = y;
                        }
                        col_in_hi = y;
                        col_in_hits += 1;
                    } else {
                        if y < col_out_lo {
                            col_out_lo = y;
                        }
                        col_out_hi = y;
                        col_out_hits += 1;
                    }
                    index += 1;
                }
                if col_in_hits > 0 {
                    in_box.include_y_span(x, z, col_in_lo, col_in_hi, col_in_hits);
                }
                if col_out_hits > 0 {
                    out_box.include_y_span(x, z, col_out_lo, col_out_hi, col_out_hits);
                }
            }
        }

        if out_box.count == 0 {
            if self.when_in_index != self.input_index {
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=self.when_in_index],
                    buffer,
                    volume,
                );
            }
            return;
        }
        if in_box.count == 0 {
            if self.when_out_index != self.input_index {
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=self.when_out_index],
                    buffer,
                    volume,
                );
            }
            return;
        }

        let eval_branch = |stack: &mut [ChunkNoiseFunctionComponent],
                           branch_idx: usize,
                           sub_box: &SubBox|
         -> BranchEval {
            if branch_idx == self.input_index {
                return BranchEval::Identity;
            }
            if let Some(c) = ChunkNoiseFunctionComponent::constant_value_at(stack, branch_idx) {
                return BranchEval::Constant(c);
            }
            let sub_vol = sub_box.sub_volume(volume);
            if !volume.is_block_step() && sub_box.count <= 8 && sub_box.count * 4 < sub_vol.size() {
                return BranchEval::SparsePoints;
            }
            let mut buf = DensityBuffer::acquire(&sub_vol);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut stack[..=branch_idx],
                &mut buf,
                &sub_vol,
            );
            BranchEval::SubVolume(sub_vol, buf)
        };

        let in_eval = eval_branch(component_stack, self.when_in_index, &in_box);
        let out_eval = eval_branch(component_stack, self.when_out_index, &out_box);

        let mut idx = 0usize;
        for z in 0..volume.size_z {
            let block_z = volume.block_z(z);
            for x in 0..volume.size_x {
                let block_x = volume.block_x(x);
                for y in 0..volume.size_y {
                    let v = buffer[idx];
                    if min_inc <= v && v < max_exc {
                        match &in_eval {
                            BranchEval::Identity => {}
                            BranchEval::Constant(c) => buffer[idx] = *c,
                            BranchEval::SparsePoints => {
                                buffer[idx] = ChunkNoiseFunctionComponent::sample_from_stack(
                                    &mut component_stack[..=self.when_in_index],
                                    &Vector3::new(block_x, volume.block_y(y), block_z),
                                );
                            }
                            BranchEval::SubVolume(sub_vol, buf) => {
                                buffer[idx] = buf[sub_vol.index_unchecked(
                                    x - in_box.min_x,
                                    y - in_box.min_y,
                                    z - in_box.min_z,
                                )];
                            }
                        }
                    } else {
                        match &out_eval {
                            BranchEval::Identity => {}
                            BranchEval::Constant(c) => buffer[idx] = *c,
                            BranchEval::SparsePoints => {
                                buffer[idx] = ChunkNoiseFunctionComponent::sample_from_stack(
                                    &mut component_stack[..=self.when_out_index],
                                    &Vector3::new(block_x, volume.block_y(y), block_z),
                                );
                            }
                            BranchEval::SubVolume(sub_vol, buf) => {
                                buffer[idx] = buf[sub_vol.index_unchecked(
                                    x - out_box.min_x,
                                    y - out_box.min_y,
                                    z - out_box.min_z,
                                )];
                            }
                        }
                    }
                    idx += 1;
                }
            }
        }
    }
}
