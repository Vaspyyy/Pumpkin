use pumpkin_data::noise_router::{
    BinaryData, BinaryOperation, ClampData, LinearData, RoundingData, RoundingOperation, UnaryData,
};
use pumpkin_util::math::vector3::Vector3;

use crate::generation::noise::router::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
    density_volume::{DensityBuffer, DensityVolume, SubBox},
};

use super::{NoiseFunctionComponentRange, StaticIndependentChunkNoiseFunctionComponentImpl};

pub struct Constant {
    value: f32,
}

impl Constant {
    pub const fn new(value: f32) -> Self {
        Self { value }
    }
}

impl NoiseFunctionComponentRange for Constant {
    #[inline]
    fn min(&self) -> f32 {
        self.value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.value
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for Constant {
    fn sample(&self, _pos: &Vector3<i32>) -> f32 {
        self.value
    }

    fn sample_volume(&self, buffer: &mut [f32], _volume: &DensityVolume) {
        buffer.fill(self.value);
    }
}

pub struct Linear {
    pub(crate) input_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static LinearData,
}

impl NoiseFunctionComponentRange for Linear {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Linear {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.data.apply_density(input_density)
    }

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
        for value in buffer.iter_mut() {
            *value = self.data.apply_density(*value);
        }
    }
}

impl Linear {
    pub const fn new(
        input_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static LinearData,
    ) -> Self {
        Self {
            input_index,
            min_value,
            max_value,
            data,
        }
    }
}

pub struct Binary {
    pub(crate) input1_index: usize,
    pub(crate) input2_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static BinaryData,
}

impl NoiseFunctionComponentRange for Binary {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Binary {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input1_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input1_index],
            pos,
        );

        match self.data.operation {
            BinaryOperation::Add => {
                let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=self.input2_index],
                    pos,
                );
                input1_density + input2_density
            }
            BinaryOperation::Mul => {
                if input1_density == 0.0 {
                    0.0
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );
                    input1_density * input2_density
                }
            }
            BinaryOperation::Min => {
                let input2_min = component_stack[self.input2_index].min();

                if input1_density < input2_min {
                    input1_density
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );

                    input1_density.min(input2_density)
                }
            }
            BinaryOperation::Max => {
                let input2_max = component_stack[self.input2_index].max();

                if input1_density > input2_max {
                    input1_density
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );

                    input1_density.max(input2_density)
                }
            }
            BinaryOperation::Sub => {
                let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=self.input2_index],
                    pos,
                );
                input1_density - input2_density
            }
            BinaryOperation::Div => {
                if input1_density == 0.0 {
                    0.0
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );
                    input1_density / input2_density
                }
            }
            BinaryOperation::Pow => {
                let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=self.input2_index],
                    pos,
                );
                f64::from(input1_density).powf(f64::from(input2_density)) as f32
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input1_index],
            buffer,
            volume,
        );
        if let Some(c) =
            ChunkNoiseFunctionComponent::constant_value_at(component_stack, self.input2_index)
        {
            match self.data.operation {
                BinaryOperation::Add => {
                    if c != 0.0 {
                        for value in buffer.iter_mut() {
                            *value += c;
                        }
                    }
                }
                BinaryOperation::Sub => {
                    if c != 0.0 {
                        for value in buffer.iter_mut() {
                            *value -= c;
                        }
                    }
                }
                BinaryOperation::Mul => {
                    if c == 0.0 {
                        buffer.fill(0.0);
                    } else if c != 1.0 {
                        for value in buffer.iter_mut() {
                            *value *= c;
                        }
                    }
                }
                BinaryOperation::Div => {
                    if c != 1.0 {
                        for value in buffer.iter_mut() {
                            if *value != 0.0 {
                                *value /= c;
                            }
                        }
                    }
                }
                BinaryOperation::Min => {
                    for value in buffer.iter_mut() {
                        *value = value.min(c);
                    }
                }
                BinaryOperation::Max => {
                    for value in buffer.iter_mut() {
                        *value = value.max(c);
                    }
                }
                BinaryOperation::Pow => {
                    let c64 = f64::from(c);
                    for value in buffer.iter_mut() {
                        *value = f64::from(*value).powf(c64) as f32;
                    }
                }
            }
            return;
        }

        let active_box = match self.data.operation {
            BinaryOperation::Mul | BinaryOperation::Div => {
                let mut b = SubBox::empty();
                let mut idx = 0usize;
                for z in 0..volume.size_z {
                    for x in 0..volume.size_x {
                        let mut lo = usize::MAX;
                        let mut hi = 0usize;
                        let mut hits = 0usize;
                        for y in 0..volume.size_y {
                            if buffer[idx] != 0.0 {
                                if y < lo {
                                    lo = y;
                                }
                                hi = y;
                                hits += 1;
                            }
                            idx += 1;
                        }
                        if hits > 0 {
                            b.include_y_span(x, z, lo, hi, hits);
                        }
                    }
                }
                if b.count == 0 {
                    buffer.fill(0.0);
                    return;
                }
                Some(b)
            }
            BinaryOperation::Min => {
                let input2_min = component_stack[self.input2_index].min();
                let mut b = SubBox::empty();
                let mut idx = 0usize;
                for z in 0..volume.size_z {
                    for x in 0..volume.size_x {
                        let mut lo = usize::MAX;
                        let mut hi = 0usize;
                        let mut hits = 0usize;
                        for y in 0..volume.size_y {
                            if buffer[idx] >= input2_min {
                                if y < lo {
                                    lo = y;
                                }
                                hi = y;
                                hits += 1;
                            }
                            idx += 1;
                        }
                        if hits > 0 {
                            b.include_y_span(x, z, lo, hi, hits);
                        }
                    }
                }
                if b.count == 0 {
                    return;
                }
                Some(b)
            }
            BinaryOperation::Max => {
                let input2_max = component_stack[self.input2_index].max();
                let mut b = SubBox::empty();
                let mut idx = 0usize;
                for z in 0..volume.size_z {
                    for x in 0..volume.size_x {
                        let mut lo = usize::MAX;
                        let mut hi = 0usize;
                        let mut hits = 0usize;
                        for y in 0..volume.size_y {
                            if buffer[idx] <= input2_max {
                                if y < lo {
                                    lo = y;
                                }
                                hi = y;
                                hits += 1;
                            }
                            idx += 1;
                        }
                        if hits > 0 {
                            b.include_y_span(x, z, lo, hi, hits);
                        }
                    }
                }
                if b.count == 0 {
                    return;
                }
                Some(b)
            }
            _ => None,
        };

        if let Some(sub_box) = active_box {
            let sub_vol = sub_box.sub_volume(volume);
            if sub_vol.size() < volume.size() {
                let mut input2 = DensityBuffer::acquire(&sub_vol);
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=self.input2_index],
                    &mut input2,
                    &sub_vol,
                );
                let mut src = 0usize;
                for z in sub_box.min_z..=sub_box.max_z {
                    for x in sub_box.min_x..=sub_box.max_x {
                        let dst = volume.index_unchecked(x, sub_box.min_y, z);
                        let dst_slice = &mut buffer[dst..dst + sub_vol.size_y];
                        let src_slice = &input2[src..src + sub_vol.size_y];
                        match self.data.operation {
                            BinaryOperation::Mul => {
                                for (v, &i2) in dst_slice.iter_mut().zip(src_slice.iter()) {
                                    if *v != 0.0 {
                                        *v *= i2;
                                    }
                                }
                            }
                            BinaryOperation::Div => {
                                for (v, &i2) in dst_slice.iter_mut().zip(src_slice.iter()) {
                                    if *v != 0.0 {
                                        *v /= i2;
                                    }
                                }
                            }
                            BinaryOperation::Min => {
                                for (v, &i2) in dst_slice.iter_mut().zip(src_slice.iter()) {
                                    *v = v.min(i2);
                                }
                            }
                            BinaryOperation::Max => {
                                for (v, &i2) in dst_slice.iter_mut().zip(src_slice.iter()) {
                                    *v = v.max(i2);
                                }
                            }
                            _ => {}
                        }
                        src += sub_vol.size_y;
                    }
                }
                return;
            }
        }

        let mut input2 = DensityBuffer::acquire(volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input2_index],
            &mut input2,
            volume,
        );
        match self.data.operation {
            BinaryOperation::Add => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value += input2;
                }
            }
            BinaryOperation::Sub => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value -= input2;
                }
            }
            BinaryOperation::Mul => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    if *value != 0.0 {
                        *value *= input2;
                    }
                }
            }
            BinaryOperation::Div => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    if *value != 0.0 {
                        *value /= input2;
                    }
                }
            }
            BinaryOperation::Min => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value = value.min(input2);
                }
            }
            BinaryOperation::Max => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value = value.max(input2);
                }
            }
            BinaryOperation::Pow => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value = f64::from(*value).powf(f64::from(input2)) as f32;
                }
            }
        }
    }
}

impl Binary {
    pub const fn new(
        input1_index: usize,
        input2_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static BinaryData,
    ) -> Self {
        Self {
            input1_index,
            input2_index,
            min_value,
            max_value,
            data,
        }
    }
}

pub struct Unary {
    pub(crate) input_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static UnaryData,
}

impl NoiseFunctionComponentRange for Unary {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Unary {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.data.apply_density(input_density)
    }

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
        for value in buffer.iter_mut() {
            *value = self.data.apply_density(*value);
        }
    }
}

impl Unary {
    pub const fn new(
        input_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static UnaryData,
    ) -> Self {
        Self {
            input_index,
            min_value,
            max_value,
            data,
        }
    }
}

pub struct Clamp {
    pub(crate) input_index: usize,
    pub(crate) data: &'static ClampData,
}

impl Clamp {
    pub const fn new(input_index: usize, data: &'static ClampData) -> Self {
        Self { input_index, data }
    }
}

impl NoiseFunctionComponentRange for Clamp {
    #[inline]
    fn min(&self) -> f32 {
        self.data.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.data.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Clamp {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.data.apply_density(input_density)
    }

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
        for value in buffer.iter_mut() {
            *value = self.data.apply_density(*value);
        }
    }
}

pub struct Lerp {
    pub(crate) alpha_index: usize,
    pub(crate) first_index: usize,
    pub(crate) second_index: usize,
    min_value: f32,
    max_value: f32,
}

impl Lerp {
    pub const fn new(
        alpha_index: usize,
        first_index: usize,
        second_index: usize,
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            alpha_index,
            first_index,
            second_index,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for Lerp {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

enum LerpInput {
    Constant(f32),
    SubVolume(DensityVolume, DensityBuffer),
}

impl StaticChunkNoiseFunctionComponentImpl for Lerp {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let alpha = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.alpha_index],
            pos,
        );
        if alpha == 0.0 {
            return ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.first_index],
                pos,
            );
        }
        if alpha == 1.0 {
            return ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.second_index],
                pos,
            );
        }
        let first = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.first_index],
            pos,
        );
        let second = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.second_index],
            pos,
        );
        first + alpha * (second - first)
    }

    #[expect(clippy::too_many_lines)]
    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.alpha_index],
            buffer,
            volume,
        );
        let mut first_box = SubBox::empty();
        let mut second_box = SubBox::empty();
        let mut idx = 0usize;
        for z in 0..volume.size_z {
            for x in 0..volume.size_x {
                let mut f_lo = usize::MAX;
                let mut f_hi = 0usize;
                let mut f_hits = 0usize;
                let mut s_lo = usize::MAX;
                let mut s_hi = 0usize;
                let mut s_hits = 0usize;
                for y in 0..volume.size_y {
                    let alpha = buffer[idx];
                    if alpha != 1.0 {
                        if y < f_lo {
                            f_lo = y;
                        }
                        f_hi = y;
                        f_hits += 1;
                    }
                    if alpha != 0.0 {
                        if y < s_lo {
                            s_lo = y;
                        }
                        s_hi = y;
                        s_hits += 1;
                    }
                    idx += 1;
                }
                if f_hits > 0 {
                    first_box.include_y_span(x, z, f_lo, f_hi, f_hits);
                }
                if s_hits > 0 {
                    second_box.include_y_span(x, z, s_lo, s_hi, s_hits);
                }
            }
        }

        if second_box.count == 0 {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.first_index],
                buffer,
                volume,
            );
            return;
        }
        if first_box.count == 0 {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.second_index],
                buffer,
                volume,
            );
            return;
        }

        let eval_input = |stack: &mut [ChunkNoiseFunctionComponent],
                          input_idx: usize,
                          sub_box: &SubBox|
         -> LerpInput {
            if let Some(c) = ChunkNoiseFunctionComponent::constant_value_at(stack, input_idx) {
                return LerpInput::Constant(c);
            }
            let sub_vol = sub_box.sub_volume(volume);
            let mut buf = DensityBuffer::acquire(&sub_vol);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut stack[..=input_idx],
                &mut buf,
                &sub_vol,
            );
            LerpInput::SubVolume(sub_vol, buf)
        };

        let first = eval_input(component_stack, self.first_index, &first_box);
        let second = eval_input(component_stack, self.second_index, &second_box);

        let mut index = 0usize;
        for z in 0..volume.size_z {
            for x in 0..volume.size_x {
                for y in 0..volume.size_y {
                    let alpha = buffer[index];
                    buffer[index] = if alpha == 0.0 {
                        match &first {
                            LerpInput::Constant(c) => *c,
                            LerpInput::SubVolume(sub_vol, buf) => {
                                buf[sub_vol.index_unchecked(
                                    x - first_box.min_x,
                                    y - first_box.min_y,
                                    z - first_box.min_z,
                                )]
                            }
                        }
                    } else if alpha == 1.0 {
                        match &second {
                            LerpInput::Constant(c) => *c,
                            LerpInput::SubVolume(sub_vol, buf) => {
                                buf[sub_vol.index_unchecked(
                                    x - second_box.min_x,
                                    y - second_box.min_y,
                                    z - second_box.min_z,
                                )]
                            }
                        }
                    } else {
                        let f = match &first {
                            LerpInput::Constant(c) => *c,
                            LerpInput::SubVolume(sub_vol, buf) => {
                                buf[sub_vol.index_unchecked(
                                    x - first_box.min_x,
                                    y - first_box.min_y,
                                    z - first_box.min_z,
                                )]
                            }
                        };
                        let s = match &second {
                            LerpInput::Constant(c) => *c,
                            LerpInput::SubVolume(sub_vol, buf) => {
                                buf[sub_vol.index_unchecked(
                                    x - second_box.min_x,
                                    y - second_box.min_y,
                                    z - second_box.min_z,
                                )]
                            }
                        };
                        f + alpha * (s - f)
                    };
                    index += 1;
                }
            }
        }
    }
}

pub struct Rounding {
    pub(crate) input_index: usize,
    pub(crate) multiple_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static RoundingData,
}

impl Rounding {
    pub const fn new(
        input_index: usize,
        multiple_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static RoundingData,
    ) -> Self {
        Self {
            input_index,
            multiple_index,
            min_value,
            max_value,
            data,
        }
    }
}

impl NoiseFunctionComponentRange for Rounding {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

#[inline]
#[must_use]
pub fn round_to_integer(input: f32, op: RoundingOperation) -> f32 {
    match op {
        RoundingOperation::Floor => input.floor(),
        RoundingOperation::Round => (input + 0.5).floor(),
        RoundingOperation::Ceil => input.ceil(),
        RoundingOperation::Truncate => {
            if input > 0.0 {
                input.floor()
            } else {
                input.ceil()
            }
        }
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Rounding {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        let multiple = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.multiple_index],
            pos,
        );
        if multiple == 0.0 {
            input
        } else {
            round_to_integer(input / multiple, self.data.operation) * multiple
        }
    }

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
        let mut multiple = DensityBuffer::acquire(volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.multiple_index],
            &mut multiple,
            volume,
        );
        for (value, multiple) in buffer.iter_mut().zip(multiple.iter()) {
            if *multiple != 0.0 {
                *value = round_to_integer(*value / multiple, self.data.operation) * multiple;
            }
        }
    }
}
