use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

pub use pumpkin_util::noise::volume::DensityVolume;

#[derive(Clone, Copy)]
pub(crate) struct SubBox {
    pub min_x: usize,
    pub max_x: usize,
    pub min_y: usize,
    pub max_y: usize,
    pub min_z: usize,
    pub max_z: usize,
    pub count: usize,
}

impl SubBox {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            min_x: usize::MAX,
            max_x: 0,
            min_y: usize::MAX,
            max_y: 0,
            min_z: usize::MAX,
            max_z: 0,
            count: 0,
        }
    }

    #[inline]
    pub const fn include_y_span(
        &mut self,
        x: usize,
        z: usize,
        min_y: usize,
        max_y: usize,
        hits: usize,
    ) {
        if x < self.min_x {
            self.min_x = x;
        }
        if x > self.max_x {
            self.max_x = x;
        }
        if min_y < self.min_y {
            self.min_y = min_y;
        }
        if max_y > self.max_y {
            self.max_y = max_y;
        }
        if z < self.min_z {
            self.min_z = z;
        }
        if z > self.max_z {
            self.max_z = z;
        }
        self.count += hits;
    }

    #[inline]
    pub const fn include(&mut self, x: usize, y: usize, z: usize) {
        self.include_y_span(x, z, y, y, 1);
    }

    #[inline]
    pub const fn sub_volume(&self, volume: &DensityVolume) -> DensityVolume {
        volume.sub_volume(
            self.min_x, self.max_x, self.min_y, self.max_y, self.min_z, self.max_z,
        )
    }
}

const MIN_BUCKET_SHIFT: usize = 4; // 16 floats
const NUM_BUCKETS: usize = 20; // up to 2^23 = 8M floats
const MAX_POOLED_PER_BUCKET: usize = 64;

thread_local! {
    static DENSITY_BUFFER_POOL: RefCell<[Vec<Box<[f32]>>; NUM_BUCKETS]> =
        const { RefCell::new([const { Vec::new() }; NUM_BUCKETS]) };
}

#[inline]
const fn bucket_for_capacity(cap: usize) -> Option<usize> {
    let shift = cap.trailing_zeros() as usize;
    if shift >= MIN_BUCKET_SHIFT && shift < MIN_BUCKET_SHIFT + NUM_BUCKETS {
        Some(shift - MIN_BUCKET_SHIFT)
    } else {
        None
    }
}

pub struct DensityBuffer {
    values: Box<[f32]>,
    len: usize,
}

impl DensityBuffer {
    #[must_use]
    pub fn acquire(volume: &DensityVolume) -> Self {
        Self::with_len(volume.size())
    }

    #[must_use]
    pub fn with_len(len: usize) -> Self {
        let cap = len.max(1 << MIN_BUCKET_SHIFT).next_power_of_two();
        let values = bucket_for_capacity(cap)
            .and_then(|bucket| DENSITY_BUFFER_POOL.with(|pool| pool.borrow_mut()[bucket].pop()))
            .unwrap_or_else(|| vec![0.0; cap].into_boxed_slice());
        Self { values, len }
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.values.len()
    }
}

impl Deref for DensityBuffer {
    type Target = [f32];

    #[inline]
    fn deref(&self) -> &[f32] {
        &self.values[..self.len]
    }
}

impl DerefMut for DensityBuffer {
    #[inline]
    fn deref_mut(&mut self) -> &mut [f32] {
        &mut self.values[..self.len]
    }
}

impl Drop for DensityBuffer {
    fn drop(&mut self) {
        let values = std::mem::take(&mut self.values);
        let cap = values.len();
        if cap.is_power_of_two()
            && let Some(bucket) = bucket_for_capacity(cap)
        {
            DENSITY_BUFFER_POOL.with(|pool| {
                let mut pools = pool.borrow_mut();
                if pools[bucket].len() < MAX_POOLED_PER_BUCKET {
                    pools[bucket].push(values);
                }
            });
        }
    }
}
