use serde::{Deserialize, Serialize};

/// Number of log-linear buckets in [`LatencyHistogram`].
///
/// Covers `0 ns` up to `> 60 seconds` with ~6-12% bucket resolution in only 1 KiB inline.
pub const HISTOGRAM_BUCKETS: usize = 128;

/// Sub-buckets per power-of-two decade (4 linear sub-buckets => max 12.5% step error).
const SUB_BUCKET_BITS: u32 = 2;
const SUB_BUCKETS: usize = 1 << SUB_BUCKET_BITS;

/// Compact fixed-size HDR-style nanosecond latency histogram.
#[derive(Debug, Clone)]
pub struct LatencyHistogram {
    buckets: Box<[u64; HISTOGRAM_BUCKETS]>,
    count: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buckets: Box::new([0; HISTOGRAM_BUCKETS]),
            count: 0,
        }
    }

    #[inline]
    pub fn record(&mut self, value_ns: u64) {
        let idx = bucket_index(value_ns);
        self.buckets[idx] = self.buckets[idx].saturating_add(1);
        self.count = self.count.saturating_add(1);
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        for (dst, src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst = dst.saturating_add(*src);
        }
    }

    pub fn clear(&mut self) {
        self.buckets.fill(0);
        self.count = 0;
    }

    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }

    /// Returns the estimated nanosecond value at `quantile` in `[0.0, 1.0]`.
    #[must_use]
    pub fn quantile_ns(&self, quantile: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let q = quantile.clamp(0.0, 1.0);
        let target = ((self.count as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (idx, &cnt) in self.buckets.iter().enumerate() {
            seen = seen.saturating_add(cnt);
            if seen >= target {
                return bucket_midpoint_ns(idx);
            }
        }
        bucket_midpoint_ns(HISTOGRAM_BUCKETS - 1)
    }

    #[must_use]
    pub fn percentiles(&self) -> PercentilesNs {
        PercentilesNs {
            p50_ns: self.quantile_ns(0.50),
            p90_ns: self.quantile_ns(0.90),
            p95_ns: self.quantile_ns(0.95),
            p99_ns: self.quantile_ns(0.99),
            p999_ns: self.quantile_ns(0.999),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PercentilesNs {
    pub p50_ns: u64,
    pub p90_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
}

#[inline]
const fn bucket_index(value_ns: u64) -> usize {
    if value_ns < (SUB_BUCKETS as u64 * 2) {
        return value_ns as usize;
    }
    let msb = value_ns.ilog2();
    let shift = msb - SUB_BUCKET_BITS;
    let sub = ((value_ns >> shift) as usize) & (SUB_BUCKETS - 1);
    let idx = ((shift as usize) + 1) * SUB_BUCKETS + sub;
    if idx >= HISTOGRAM_BUCKETS {
        HISTOGRAM_BUCKETS - 1
    } else {
        idx
    }
}

#[inline]
const fn bucket_bounds_ns(idx: usize) -> (u64, u64) {
    if idx < SUB_BUCKETS * 2 {
        return (idx as u64, idx as u64);
    }
    let group = (idx / SUB_BUCKETS) - 1;
    let sub = (idx % SUB_BUCKETS) as u64;
    let base = (SUB_BUCKETS as u64 + sub) << group;
    let width = 1u64 << group;
    (base, base.saturating_add(width.saturating_sub(1)))
}

#[inline]
const fn bucket_midpoint_ns(idx: usize) -> u64 {
    let (lo, hi) = bucket_bounds_ns(idx);
    lo + ((hi - lo) / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_track_distribution_closely() {
        let mut hist = LatencyHistogram::new();
        for i in 1..=1000u64 {
            hist.record(i * 1_000); // 1us .. 1000us
        }
        let p = hist.percentiles();
        assert!((440_000..=560_000).contains(&p.p50_ns), "p50={}", p.p50_ns);
        assert!(
            (850_000..=1_050_000).contains(&p.p95_ns),
            "p95={}",
            p.p95_ns
        );
        assert!(
            (900_000..=1_100_000).contains(&p.p99_ns),
            "p99={}",
            p.p99_ns
        );
    }
}
