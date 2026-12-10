//! Folia-style static 4-wave checkerboard spatial region scheduler for entity ticking.
//!
//! Entities are partitioned into static 2×2-chunk (32×32-block) spatial regions
//! colored into 4 checkerboard waves (`color = ((rx & 1) << 1) | (rz & 1)`).
//! Any two regions in the same wave are separated by at least 2 full chunks
//! (32 blocks), guaranteeing disjoint chunks, disjoint `EntityIndex` cells, and
//! isolated local interactions without the O(N²) reach-graph planning cost or
//! conservative serial fallbacks of `entity_islands`.

use pumpkin_util::math::vector2::Vector2;
use rustc_hash::FxHashMap;

/// Bit shift from chunk coordinates to region coordinates (`1 << 1 = 2` chunks = 32 blocks).
pub const REGION_CHUNK_SHIFT: i32 = 1;

/// Minimum tickable entity count before dispatching multi-region waves onto Rayon.
pub const PARALLEL_ENTITY_THRESHOLD: usize = 16;

/// Reusable 4-wave spatial bucket storage held on `World` so planning allocates
/// zero heap memory in steady state.
#[derive(Default)]
pub struct RegionScheduler {
    waves: [Vec<Vec<usize>>; 4],
    region_index: [FxHashMap<(i32, i32), usize>; 4],
    pool: Vec<Vec<usize>>,
}

impl RegionScheduler {
    /// Partitions `chunks` (parallel to `tickable`) into 4 checkerboard waves of
    /// non-empty entity index buckets, sorted largest-first within each wave for
    /// balanced Rayon work-stealing.
    ///
    /// Returns the total number of non-empty regions across all 4 waves.
    pub fn partition(&mut self, chunks: impl Iterator<Item = (usize, Vector2<i32>)>) -> usize {
        for color in 0..4 {
            while let Some(mut bucket) = self.waves[color].pop() {
                bucket.clear();
                self.pool.push(bucket);
            }
            self.region_index[color].clear();
        }

        for (index, chunk) in chunks {
            let rx = chunk.x >> REGION_CHUNK_SHIFT;
            let rz = chunk.y >> REGION_CHUNK_SHIFT;
            let color = (((rx & 1) << 1) | (rz & 1)) as usize;
            if let Some(&bucket_idx) = self.region_index[color].get(&(rx, rz)) {
                self.waves[color][bucket_idx].push(index);
            } else {
                let mut bucket = self.pool.pop().unwrap_or_else(|| Vec::with_capacity(16));
                bucket.push(index);
                let bucket_idx = self.waves[color].len();
                self.waves[color].push(bucket);
                self.region_index[color].insert((rx, rz), bucket_idx);
            }
        }

        let mut total_regions = 0usize;
        for wave in &mut self.waves {
            if wave.len() > 1 {
                wave.sort_unstable_by_key(|bucket| std::cmp::Reverse(bucket.len()));
            }
            total_regions += wave.len();
        }
        total_regions
    }

    /// Returns the 4 checkerboard waves of entity-index buckets.
    #[must_use]
    pub const fn waves(&self) -> &[Vec<Vec<usize>>; 4] {
        &self.waves
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_wave_regions_are_at_least_two_chunks_apart() {
        let mut sched = RegionScheduler::default();
        let mut chunks = Vec::new();
        for cx in -4..=4 {
            for cz in -4..=4 {
                chunks.push(Vector2::new(cx, cz));
            }
        }
        let regions = sched.partition(chunks.iter().copied().enumerate());
        assert_eq!(regions, 25);

        // Verify every entity appears in exactly one wave and one bucket,
        // and all regions within the same wave have |dx| >= 2 or |dz| >= 2 in region space.
        let mut seen = vec![false; chunks.len()];
        for (color, wave) in sched.waves().iter().enumerate() {
            assert!(
                wave.len() >= 4,
                "wave {color} should parallelize a 9x9 area"
            );
            let mut coords = Vec::new();
            for bucket in wave {
                let first = chunks[bucket[0]];
                let key = (first.x >> REGION_CHUNK_SHIFT, first.y >> REGION_CHUNK_SHIFT);
                coords.push(key);
                for &idx in bucket {
                    assert!(!seen[idx]);
                    seen[idx] = true;
                    let c = chunks[idx];
                    assert_eq!((c.x >> REGION_CHUNK_SHIFT, c.y >> REGION_CHUNK_SHIFT), key);
                }
            }
            for (i, &(ax, az)) in coords.iter().enumerate() {
                for &(bx, bz) in &coords[i + 1..] {
                    let sep = (ax - bx).abs().max((az - bz).abs());
                    assert!(
                        sep >= 2,
                        "regions ({ax},{az}) and ({bx},{bz}) in wave {color} are too close"
                    );
                }
            }
        }
        assert!(seen.into_iter().all(|s| s));
    }
}
