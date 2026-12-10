//! Exact `ReTerraForged` 0.0.36 noise engine (`worldgen/noise/*`).
//!
//! All base noise modules (`Perlin`, `Perlin2`, `Simplex`, `Simplex2`, `PerlinRidge`,
//! `Billow`, `Cubic`, `Worley`, `WorleyEdge`) normalize their `compute()` output to `[0.0, 1.0]`
//! while faithfully preserving `ReTerraForged`'s `min_value()` / `max_value()` metadata
//! (including `Cubic`'s signed `[-bound, +bound]` metadata quirk used by `makePlateau`).

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use crate::tables::CELL_2D;

pub const X_PRIME: i32 = 1619;
pub const Y_PRIME: i32 = 31337;
pub const CUBIC_2D_BOUNDING: f32 = 0.444_444_45;
pub const PI2: f32 = std::f32::consts::TAU;
pub const SQRT2: f32 = std::f32::consts::SQRT_2;

pub const GRAD_2D: [(f32, f32); 8] = [
    (-1.0, -1.0),
    (1.0, -1.0),
    (-1.0, 1.0),
    (1.0, 1.0),
    (0.0, -1.0),
    (-1.0, 0.0),
    (0.0, 1.0),
    (1.0, 0.0),
];

pub const GRAD_2D_24: [(f32, f32); 32] = [
    (0.13052619, 0.9914449),
    (0.38268343, 0.9238795),
    (0.6087614, 0.7933533),
    (0.6087614, 0.7933533),
    (0.7933533, 0.6087614),
    (0.9238795, 0.38268343),
    (0.9914449, 0.13052619),
    (0.9914449, 0.13052619),
    (0.9914449, -0.13052619),
    (0.9238795, -0.38268343),
    (0.7933533, -0.6087614),
    (0.7933533, -0.6087614),
    (0.6087614, -0.7933533),
    (0.38268343, -0.9238795),
    (0.13052619, -0.9914449),
    (0.13052619, -0.9914449),
    (-0.13052619, -0.9914449),
    (-0.38268343, -0.9238795),
    (-0.6087614, -0.7933533),
    (-0.6087614, -0.7933533),
    (-0.7933533, -0.6087614),
    (-0.9238795, -0.38268343),
    (-0.9914449, -0.13052619),
    (-0.9914449, -0.13052619),
    (-0.9914449, 0.13052619),
    (-0.9238795, 0.38268343),
    (-0.7933533, 0.6087614),
    (-0.7933533, 0.6087614),
    (-0.6087614, 0.7933533),
    (-0.38268343, 0.9238795),
    (-0.13052619, 0.9914449),
    (-0.13052619, 0.9914449),
];

const PERLIN_SIGNALS: [f32; 7] = [1.0, 0.9, 0.83, 0.75, 0.64, 0.62, 0.61];
const SIMPLEX_SIGNALS: [f32; 7] = [1.0, 0.989, 0.81, 0.781, 0.708, 0.702, 0.696];

const SIN_BITS: usize = 12;
const SIN_MASK: usize = (1 << SIN_BITS) - 1;
const SIN_COUNT: usize = SIN_MASK + 1;
const RAD_TO_INDEX: f32 = SIN_COUNT as f32 / PI2;
const DEG_TO_INDEX: f32 = SIN_COUNT as f32 / 360.0;

fn sin_lut() -> &'static [f32; SIN_COUNT] {
    static LUT: OnceLock<[f32; SIN_COUNT]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; SIN_COUNT];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = (((i as f32 + 0.5) / SIN_COUNT as f32 * PI2) as f64).sin() as f32;
        }
        let mut deg = 0;
        while deg < 360 {
            let idx = ((deg as f32 * DEG_TO_INDEX) as i32 as usize) & SIN_MASK;
            table[idx] = ((deg as f64) * std::f64::consts::PI / 180.0).sin() as f32;
            deg += 90;
        }
        table
    })
}

#[inline]
#[must_use]
pub fn fast_sin(r: f32) -> f32 {
    let idx = ((r * RAD_TO_INDEX) as i32 as usize) & SIN_MASK;
    sin_lut()[idx]
}

#[inline]
#[must_use]
pub fn fast_cos(r: f32) -> f32 {
    fast_sin(r + std::f32::consts::FRAC_PI_2)
}

#[inline]
#[must_use]
pub const fn hash2d(seed: i32, x: i32, y: i32) -> i32 {
    let mut h = seed ^ (X_PRIME.wrapping_mul(x)) ^ (Y_PRIME.wrapping_mul(y));
    h = h.wrapping_mul(h).wrapping_mul(h).wrapping_mul(60493);
    h ^ (h >> 13)
}

#[inline]
#[must_use]
pub fn val_coord_2d(seed: i32, x: i32, y: i32) -> f32 {
    let n = seed ^ (X_PRIME.wrapping_mul(x)) ^ (Y_PRIME.wrapping_mul(y));
    n.wrapping_mul(n).wrapping_mul(n).wrapping_mul(60493) as f32 / 2.1474836e9
}

#[inline]
#[must_use]
pub const fn cell_2d(seed: i32, x: i32, y: i32) -> (f32, f32) {
    CELL_2D[(hash2d(seed, x, y) & 0xFF) as usize]
}

#[inline]
#[must_use]
pub fn grad_coord_2d(seed: i32, x: i32, y: i32, xd: f32, yd: f32) -> f32 {
    let (gx, gy) = GRAD_2D[(hash2d(seed, x, y) & 7) as usize];
    xd * gx + yd * gy
}

#[inline]
#[must_use]
pub fn grad_coord_2d_24(seed: i32, x: i32, y: i32, xd: f32, yd: f32) -> f32 {
    let h = hash2d(seed, x, y);
    let idx = ((((h & 0x3F_FFFF) as f32) * 1.333_333_4) as i32 & 31) as usize;
    let (gx, gy) = GRAD_2D_24[idx];
    xd * gx + yd * gy
}

#[inline]
#[must_use]
pub const fn floor(f: f32) -> i32 {
    if f >= 0.0 { f as i32 } else { f as i32 - 1 }
}

#[inline]
#[must_use]
pub const fn round(f: f32) -> i32 {
    if f >= 0.0 {
        (f + 0.5) as i32
    } else {
        (f - 0.5) as i32
    }
}

#[inline]
#[must_use]
pub const fn clamp(v: f32, min: f32, max: f32) -> f32 {
    if v < min {
        min
    } else if v > max {
        max
    } else {
        v
    }
}

#[inline]
#[must_use]
pub fn map(value: f32, min: f32, max: f32, range: f32) -> f32 {
    let dif = clamp(value, min, max) - min;
    if dif >= range { 1.0 } else { dif / range }
}

#[inline]
#[must_use]
pub fn alpha(value: f32, min: f32, max: f32) -> f32 {
    let range = max - min;
    if range == 0.0 {
        if value >= max { 1.0 } else { 0.0 }
    } else {
        (value - min) / range
    }
}

#[inline]
#[must_use]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + t * (b - a)
}

#[inline]
#[must_use]
pub fn cubic_lerp(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let p = (d - c) - (a - b);
    t * t * t * p + t * t * (a - b - p) + t * (c - a) + b
}

#[inline]
#[must_use]
pub const fn seed_pair(x: i32, z: i32) -> i64 {
    ((x as u32 as u64) | ((z as u32 as u64) << 32)) as i64
}

#[inline]
#[must_use]
pub const fn copy_sign(value: f32, sign: f32) -> f32 {
    if (sign < 0.0 && value > 0.0) || (sign > 0.0 && value < 0.0) {
        -value
    } else {
        value
    }
}

#[inline]
#[must_use]
pub fn pow_int(value: f32, power: i32) -> f32 {
    match power {
        0 => 1.0,
        1 => value,
        2 => value * value,
        3 => value * value * value,
        4 => value * value * value * value,
        _ if power > 0 => {
            let mut r = 1.0;
            for _ in 0..power {
                r *= value;
            }
            r
        }
        _ => value.powi(power),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interpolation {
    Linear,
    Curve3,
    Curve4,
}

impl Interpolation {
    #[inline]
    #[must_use]
    pub fn apply(self, t: f32) -> f32 {
        match self {
            Self::Linear => t,
            Self::Curve3 => t * t * (3.0 - 2.0 * t),
            Self::Curve4 => t * t * t * (t * (t * 6.0 - 15.0) + 10.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistanceFunction {
    Euclidean,
    Manhattan,
    Natural,
}

impl DistanceFunction {
    #[inline]
    #[must_use]
    pub fn apply(self, dx: f32, dy: f32) -> f32 {
        match self {
            Self::Euclidean => dx * dx + dy * dy,
            Self::Manhattan => dx.abs() + dy.abs(),
            Self::Natural => dx.abs() + dy.abs() + dx * dx + dy * dy,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeFunction {
    Distance2,
    Distance2Add,
    Distance2Sub,
    Distance2Mul,
    Distance2Div,
}

impl EdgeFunction {
    #[inline]
    #[must_use]
    pub fn apply(self, d1: f32, d2: f32) -> f32 {
        match self {
            Self::Distance2 => d2 - 1.0,
            Self::Distance2Add => d2 + d1 - 1.0,
            Self::Distance2Sub => d2 - d1 - 1.0,
            Self::Distance2Mul => d2 * d1 - 1.0,
            Self::Distance2Div => d1 / d2 - 1.0,
        }
    }

    #[inline]
    #[must_use]
    pub const fn bounds(self) -> (f32, f32, f32) {
        match self {
            Self::Distance2 => (-1.0, 1.0, 2.0),
            Self::Distance2Add => (-1.0, 1.6, 2.6),
            Self::Distance2Sub => (-1.0, 0.8, 1.8),
            Self::Distance2Mul => (-1.0, 0.7, 1.7),
            Self::Distance2Div => (-1.0, 0.0, 1.0),
        }
    }

    #[inline]
    #[must_use]
    pub fn map_value(self, v: f32) -> f32 {
        let (min, max, range) = self.bounds();
        map(v, min, max, range)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SCurve {
    lower: f32,
    upper: f32,
}

impl SCurve {
    #[must_use]
    pub const fn new(lower: f32, upper: f32) -> Self {
        let u = if upper < 0.0 && upper < -lower {
            -lower
        } else {
            upper
        };
        Self { lower, upper: u }
    }

    #[inline]
    #[must_use]
    pub fn apply(self, f: f32) -> f32 {
        f.powf(self.lower + self.upper * f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErosionBlendMode {
    Constant,
    InputLinear,
    OutputLinear,
}

/// Raw single-octave Perlin sample (`[-1, 1]` approx).
#[inline]
#[must_use]
pub fn single_perlin(x: f32, y: f32, seed: i32, interp: Interpolation) -> f32 {
    let x0 = floor(x);
    let y0 = floor(y);
    let x1 = x0 + 1;
    let y1 = y0 + 1;
    let xs = interp.apply(x - x0 as f32);
    let ys = interp.apply(y - y0 as f32);
    let xd0 = x - x0 as f32;
    let yd0 = y - y0 as f32;
    let xd1 = xd0 - 1.0;
    let yd1 = yd0 - 1.0;
    let xf0 = lerp(
        grad_coord_2d(seed, x0, y0, xd0, yd0),
        grad_coord_2d(seed, x1, y0, xd1, yd0),
        xs,
    );
    let xf1 = lerp(
        grad_coord_2d(seed, x0, y1, xd0, yd1),
        grad_coord_2d(seed, x1, y1, xd1, yd1),
        xs,
    );
    lerp(xf0, xf1, ys)
}

/// Raw single-octave Perlin2 sample using 24-direction gradients.
#[inline]
#[must_use]
pub fn single_perlin2(x: f32, y: f32, seed: i32, interp: Interpolation) -> f32 {
    let x0 = floor(x);
    let y0 = floor(y);
    let x1 = x0 + 1;
    let y1 = y0 + 1;
    let xs = interp.apply(x - x0 as f32);
    let ys = interp.apply(y - y0 as f32);
    let xd0 = x - x0 as f32;
    let yd0 = y - y0 as f32;
    let xd1 = xd0 - 1.0;
    let yd1 = yd0 - 1.0;
    let xf0 = lerp(
        grad_coord_2d_24(seed, x0, y0, xd0, yd0),
        grad_coord_2d_24(seed, x1, y0, xd1, yd0),
        xs,
    );
    let xf1 = lerp(
        grad_coord_2d_24(seed, x0, y1, xd0, yd1),
        grad_coord_2d_24(seed, x1, y1, xd1, yd1),
        xs,
    );
    lerp(xf0, xf1, ys)
}

/// Raw single-octave Simplex sample (`scaler = 79.869484` for Simplex, `99.83685` for Simplex2).
#[inline]
#[must_use]
pub fn single_simplex(x: f32, y: f32, seed: i32, scaler: f32) -> f32 {
    const F2: f32 = 0.366_025_42;
    const G2: f32 = 0.211_324_87;
    const G22: f32 = 0.422_649_74;

    let t = (x + y) * F2;
    let i = floor(x + t);
    let j = floor(y + t);
    let t = (i + j) as f32 * G2;
    let x0 = x - (i as f32 - t);
    let y0 = y - (j as f32 - t);

    let (i1, j1) = if x0 > y0 { (1, 0) } else { (0, 1) };
    let x1 = x0 - i1 as f32 + G2;
    let y1 = y0 - j1 as f32 + G2;
    let x2 = x0 - 1.0 + G22;
    let y2 = y0 - 1.0 + G22;

    let mut t0 = 0.5 - x0 * x0 - y0 * y0;
    let n0 = if t0 < 0.0 {
        0.0
    } else {
        t0 *= t0;
        t0 * t0 * grad_coord_2d_24(seed, i, j, x0, y0)
    };

    let mut t1 = 0.5 - x1 * x1 - y1 * y1;
    let n1 = if t1 < 0.0 {
        0.0
    } else {
        t1 *= t1;
        t1 * t1 * grad_coord_2d_24(seed, i + i1, j + j1, x1, y1)
    };

    let mut t2 = 0.5 - x2 * x2 - y2 * y2;
    let n2 = if t2 < 0.0 {
        0.0
    } else {
        t2 *= t2;
        t2 * t2 * grad_coord_2d_24(seed, i + 1, j + 1, x2, y2)
    };

    scaler * (n0 + n1 + n2)
}

#[inline]
#[must_use]
pub fn single_simplex2(x: f32, y: f32, seed: i32) -> f32 {
    single_simplex(x, y, seed, 99.836_85)
}

#[inline]
#[must_use]
fn single_cubic(x: f32, y: f32, seed: i32) -> f32 {
    let x1 = floor(x);
    let y1 = floor(y);
    let x0 = x1 - 1;
    let y0 = y1 - 1;
    let x2 = x1 + 1;
    let y2 = y1 + 1;
    let x3 = x1 + 2;
    let y3 = y1 + 2;
    let xs = x - x1 as f32;
    let ys = y - y1 as f32;

    cubic_lerp(
        cubic_lerp(
            val_coord_2d(seed, x0, y0),
            val_coord_2d(seed, x1, y0),
            val_coord_2d(seed, x2, y0),
            val_coord_2d(seed, x3, y0),
            xs,
        ),
        cubic_lerp(
            val_coord_2d(seed, x0, y1),
            val_coord_2d(seed, x1, y1),
            val_coord_2d(seed, x2, y1),
            val_coord_2d(seed, x3, y1),
            xs,
        ),
        cubic_lerp(
            val_coord_2d(seed, x0, y2),
            val_coord_2d(seed, x1, y2),
            val_coord_2d(seed, x2, y2),
            val_coord_2d(seed, x3, y2),
            xs,
        ),
        cubic_lerp(
            val_coord_2d(seed, x0, y3),
            val_coord_2d(seed, x1, y3),
            val_coord_2d(seed, x2, y3),
            val_coord_2d(seed, x3, y3),
            xs,
        ),
        ys,
    ) * CUBIC_2D_BOUNDING
}

/// Domain coordinate warper (`worldgen/noise/domain/*`).
#[derive(Clone, Debug)]
pub struct Domain(Arc<DomainKind>);

#[derive(Debug)]
enum DomainKind {
    Direct,
    DomainWarp { x: Noise, z: Noise, distance: Noise },
    DirectionWarp { direction: Noise, strength: Noise },
    AddWarp { a: Domain, b: Domain },
    CompoundWarp { a: Domain, b: Domain },
}

impl Domain {
    #[must_use]
    pub fn direct() -> Self {
        Self(Arc::new(DomainKind::Direct))
    }

    #[must_use]
    pub fn domain_warp(x: Noise, z: Noise, distance: Noise) -> Self {
        let map_half = |n: Noise| {
            if (n.min_value() - (-0.5)).abs() < 1e-6 && (n.max_value() - 0.5).abs() < 1e-6 {
                n
            } else {
                noises::map_noise(n, noises::constant(-0.5), noises::constant(0.5))
            }
        };
        Self(Arc::new(DomainKind::DomainWarp {
            x: map_half(x),
            z: map_half(z),
            distance,
        }))
    }

    #[must_use]
    pub fn direction_warp(direction: Noise, strength: Noise) -> Self {
        Self(Arc::new(DomainKind::DirectionWarp {
            direction,
            strength,
        }))
    }

    #[must_use]
    pub fn combine_add(a: Self, b: Self) -> Self {
        Self(Arc::new(DomainKind::AddWarp { a, b }))
    }

    #[must_use]
    pub fn compound(a: Self, b: Self) -> Self {
        Self(Arc::new(DomainKind::CompoundWarp { a, b }))
    }

    #[inline]
    #[must_use]
    pub fn get_offsets(&self, x: f32, z: f32, seed: i32) -> (f32, f32) {
        match self.0.as_ref() {
            DomainKind::Direct => (0.0, 0.0),
            DomainKind::DomainWarp {
                x: nx,
                z: nz,
                distance,
            } => {
                let d = distance.compute(x, z, seed);
                (nx.compute(x, z, seed) * d, nz.compute(x, z, seed) * d)
            }
            DomainKind::DirectionWarp {
                direction,
                strength,
            } => {
                let angle = direction.compute(x, z, seed) * PI2;
                let s = strength.compute(x, z, seed);
                (fast_sin(angle) * s, fast_cos(angle) * s)
            }
            DomainKind::AddWarp { a, b } => {
                let (ax, az) = a.get_offsets(x, z, seed);
                let (bx, bz) = b.get_offsets(x, z, seed);
                (ax + bx, az + bz)
            }
            DomainKind::CompoundWarp { a, b } => {
                let (ax, az) = a.get_offsets(x, z, seed);
                b.get_offsets(x + ax, z + az, seed)
            }
        }
    }

    #[inline]
    #[must_use]
    pub fn warp(&self, x: f32, z: f32, seed: i32) -> (f32, f32) {
        let (ox, oz) = self.get_offsets(x, z, seed);
        (x + ox, z + oz)
    }
}

#[derive(Clone, Copy, Debug)]
struct TerraceStep {
    value: f32,
    lower_bound: f32,
    upper_bound: f32,
}

#[derive(Clone, Debug)]
pub enum CellLookup {
    CellValue,
    NoiseLookup(Noise),
}

/// Shareable, immutable `ReTerraForged` 2D noise module (`worldgen/noise/module/*`).
#[derive(Clone, Debug)]
pub struct Noise(Arc<NoiseKind>);

#[derive(Debug)]
enum NoiseKind {
    Constant(f32),
    Perlin {
        seed: i32,
        octaves: i32,
        lacunarity: f32,
        gain: f32,
        interp: Interpolation,
        min: f32,
        max: f32,
        use_24: bool,
    },
    Simplex {
        octaves: i32,
        lacunarity: f32,
        gain: f32,
        scaler: f32,
        min: f32,
        max: f32,
    },
    PerlinRidge {
        octaves: usize,
        lacunarity: f32,
        gain: f32,
        interp: Interpolation,
        spectral: [f32; 30],
        max_bound: f32,
        invert_billow: bool,
    },
    Cubic {
        octaves: i32,
        lacunarity: f32,
        gain: f32,
        bound: f32,
    },
    Worley {
        distance: f32,
        dist_fn: DistanceFunction,
        lookup: CellLookup,
    },
    WorleyEdge {
        distance: f32,
        dist_fn: DistanceFunction,
        edge_fn: EdgeFunction,
    },
    White,
    LegacyTemperature {
        frequency: f32,
        power: i32,
    },
    LegacyMoisture {
        source: Noise,
        power: i32,
    },
    ShiftSeed {
        input: Noise,
        shift: i32,
    },
    Frequency {
        input: Noise,
        x_freq: f32,
        z_freq: f32,
    },
    Map {
        alpha: Noise,
        from: Noise,
        to: Noise,
        in_min: f32,
        in_range: f32,
    },
    Clamp {
        input: Noise,
        min: Noise,
        max: Noise,
    },
    Invert {
        input: Noise,
        in_min: f32,
        in_max: f32,
    },
    Alpha {
        input: Noise,
        alpha: f32,
    },
    Add {
        a: Noise,
        b: Noise,
        min: f32,
        max: f32,
    },
    Mul {
        a: Noise,
        b: Noise,
        min: f32,
        max: f32,
    },
    Min {
        a: Noise,
        b: Noise,
        min: f32,
        max: f32,
    },
    Max {
        a: Noise,
        b: Noise,
        min: f32,
        max: f32,
    },
    Power {
        input: Noise,
        power: f32,
    },
    PowerCurve {
        input: Noise,
        power: f32,
        mid: f32,
        min: f32,
        max: f32,
        range: f32,
    },
    Boost {
        input: Noise,
        iterations: i32,
    },
    Curve {
        input: Noise,
        interp: Interpolation,
    },
    Gradient {
        input: Noise,
        lower: f32,
        upper: f32,
        strength: f32,
    },
    Blend {
        alpha: Noise,
        lower: Noise,
        upper: Noise,
        blend_lower: f32,
        blend_upper: f32,
        blend_range: f32,
        interp: Interpolation,
        min: f32,
        max: f32,
    },
    Threshold {
        control: Noise,
        lower: Noise,
        upper: Noise,
        threshold: f32,
        min: f32,
        max: f32,
    },
    Steps {
        input: Noise,
        steps: f32,
        slope_min: f32,
        slope_max: f32,
        slope_range: f32,
        curve: Interpolation,
    },
    Terrace {
        input: Noise,
        ramp: f32,
        cliff: f32,
        ramp_height: f32,
        steps: Vec<TerraceStep>,
    },
    AdvancedTerrace {
        source: Noise,
        modulation: Noise,
        mask: Noise,
        slope: f32,
        blend_min: f32,
        blend_max: f32,
        blend_range: f32,
        steps: i32,
        octaves: i32,
        denom: f32,
    },
    ErosionNoise {
        input: Noise,
        seed: i32,
        octaves: i32,
        strength: f32,
        grid_size: f32,
        amplitude: f32,
        lacunarity: f32,
        distance_falloff: f32,
        blend_mode: ErosionBlendMode,
    },
    Warp {
        input: Noise,
        domain: Domain,
    },
}

impl Noise {
    #[must_use]
    pub fn min_value(&self) -> f32 {
        match self.0.as_ref() {
            NoiseKind::Constant(v) => *v,
            NoiseKind::Perlin { .. }
            | NoiseKind::Simplex { .. }
            | NoiseKind::PerlinRidge { .. }
            | NoiseKind::WorleyEdge { .. }
            | NoiseKind::White
            | NoiseKind::LegacyTemperature { .. }
            | NoiseKind::LegacyMoisture { .. }
            | NoiseKind::Boost { .. }
            | NoiseKind::ErosionNoise { .. } => 0.0,
            NoiseKind::Cubic { bound, .. } => -bound,
            NoiseKind::Worley { lookup, .. } => match lookup {
                CellLookup::CellValue => 0.0,
                CellLookup::NoiseLookup(n) => n.min_value(),
            },
            NoiseKind::ShiftSeed { input, .. }
            | NoiseKind::Frequency { input, .. }
            | NoiseKind::Invert { input, .. }
            | NoiseKind::Alpha { input, .. }
            | NoiseKind::Power { input, .. }
            | NoiseKind::PowerCurve { input, .. }
            | NoiseKind::Curve { input, .. }
            | NoiseKind::Gradient { input, .. }
            | NoiseKind::Steps { input, .. }
            | NoiseKind::Terrace { input, .. }
            | NoiseKind::Warp { input, .. } => input.min_value(),
            NoiseKind::AdvancedTerrace { source, .. } => source.min_value(),
            NoiseKind::Map { from, .. } => from.min_value(),
            NoiseKind::Clamp { min, .. } => min.min_value(),
            NoiseKind::Add { min, .. }
            | NoiseKind::Mul { min, .. }
            | NoiseKind::Min { min, .. }
            | NoiseKind::Max { min, .. }
            | NoiseKind::Blend { min, .. }
            | NoiseKind::Threshold { min, .. } => *min,
        }
    }

    #[must_use]
    pub fn max_value(&self) -> f32 {
        match self.0.as_ref() {
            NoiseKind::Constant(v) => *v,
            NoiseKind::Perlin { .. }
            | NoiseKind::Simplex { .. }
            | NoiseKind::PerlinRidge { .. }
            | NoiseKind::WorleyEdge { .. }
            | NoiseKind::White
            | NoiseKind::LegacyTemperature { .. }
            | NoiseKind::LegacyMoisture { .. }
            | NoiseKind::Boost { .. }
            | NoiseKind::ErosionNoise { .. } => 1.0,
            NoiseKind::Cubic { bound, .. } => *bound,
            NoiseKind::Worley { lookup, .. } => match lookup {
                CellLookup::CellValue => 1.0,
                CellLookup::NoiseLookup(n) => n.max_value(),
            },
            NoiseKind::ShiftSeed { input, .. }
            | NoiseKind::Frequency { input, .. }
            | NoiseKind::Invert { input, .. }
            | NoiseKind::Alpha { input, .. }
            | NoiseKind::Power { input, .. }
            | NoiseKind::PowerCurve { input, .. }
            | NoiseKind::Curve { input, .. }
            | NoiseKind::Gradient { input, .. }
            | NoiseKind::Steps { input, .. }
            | NoiseKind::Terrace { input, .. }
            | NoiseKind::Warp { input, .. } => input.max_value(),
            NoiseKind::AdvancedTerrace { source, .. } => source.max_value(),
            NoiseKind::Map { to, .. } => to.max_value(),
            NoiseKind::Clamp { max, .. } => max.max_value(),
            NoiseKind::Add { max, .. }
            | NoiseKind::Mul { max, .. }
            | NoiseKind::Min { max, .. }
            | NoiseKind::Max { max, .. }
            | NoiseKind::Blend { max, .. }
            | NoiseKind::Threshold { max, .. } => *max,
        }
    }

    #[expect(clippy::too_many_lines)]
    #[must_use]
    pub fn compute(&self, mut x: f32, mut z: f32, seed: i32) -> f32 {
        match self.0.as_ref() {
            NoiseKind::Constant(v) => *v,
            NoiseKind::Perlin {
                seed: local_seed,
                octaves,
                lacunarity,
                gain,
                interp,
                min,
                max,
                use_24,
            } => {
                let mut sum = 0.0f32;
                let mut amp = *gain;
                for i in 0..*octaves {
                    let s = local_seed.wrapping_add(i);
                    let sample = if *use_24 {
                        single_perlin2(x, z, s, *interp)
                    } else {
                        single_perlin(x, z, s, *interp)
                    };
                    sum += sample * amp;
                    x *= *lacunarity;
                    z *= *lacunarity;
                    amp *= *gain;
                }
                map(sum, *min, *max, max - min)
            }
            NoiseKind::Simplex {
                octaves,
                lacunarity,
                gain,
                scaler,
                min,
                max,
            } => {
                let mut sum = single_simplex(x, z, seed, *scaler);
                let mut amp = 1.0f32;
                for i in 1..*octaves {
                    x *= *lacunarity;
                    z *= *lacunarity;
                    amp *= *gain;
                    sum += single_simplex(x, z, seed.wrapping_add(i), *scaler) * amp;
                }
                map(sum, *min, *max, max - min)
            }
            NoiseKind::PerlinRidge {
                octaves,
                lacunarity,
                gain,
                interp,
                spectral,
                max_bound,
                invert_billow,
            } => {
                let mut amp = 2.0f32;
                let mut value = 0.0f32;
                let mut weight = 1.0f32;
                for (i, &spec) in spectral.iter().take(*octaves).enumerate() {
                    let mut s =
                        1.0 - single_perlin(x, z, seed.wrapping_add(i as i32), *interp).abs();
                    s = s * s * weight;
                    weight = clamp(s * amp, 0.0, 1.0);
                    value += s * spec;
                    x *= *lacunarity;
                    z *= *lacunarity;
                    amp *= *gain;
                }
                let mapped = map(value, 0.0, *max_bound, *max_bound);
                if *invert_billow { 1.0 - mapped } else { mapped }
            }
            NoiseKind::Cubic {
                octaves,
                lacunarity,
                gain,
                bound,
            } => {
                let mut sum = single_cubic(x, z, seed);
                let mut amp = 1.0f32;
                for i in 1..*octaves {
                    x *= *lacunarity;
                    z *= *lacunarity;
                    amp *= *gain;
                    sum += single_cubic(x, z, seed.wrapping_add(i)) * amp;
                }
                map(sum, -bound, *bound, 2.0 * bound)
            }
            NoiseKind::Worley {
                distance,
                dist_fn,
                lookup,
            } => {
                let xi = floor(x);
                let yi = floor(z);
                let mut nearest = f32::MAX;
                let mut win_x = xi;
                let mut win_y = yi;
                let mut win_vec = (0.0f32, 0.0f32);
                for dy in -1..=1 {
                    let cy = yi + dy;
                    for dx in -1..=1 {
                        let cx = xi + dx;
                        let vec = cell_2d(seed, cx, cy);
                        let px = cx as f32 + vec.0 * *distance;
                        let py = cy as f32 + vec.1 * *distance;
                        let d = dist_fn.apply(px - x, py - z);
                        if d < nearest {
                            nearest = d;
                            win_x = cx;
                            win_y = cy;
                            win_vec = vec;
                        }
                    }
                }
                match lookup {
                    CellLookup::CellValue => map(val_coord_2d(seed, win_x, win_y), -1.0, 1.0, 2.0),
                    CellLookup::NoiseLookup(n) => {
                        n.compute(win_x as f32 + win_vec.0, win_y as f32 + win_vec.1, seed)
                    }
                }
            }
            NoiseKind::WorleyEdge {
                distance,
                dist_fn,
                edge_fn,
            } => {
                let xi = floor(x);
                let yi = floor(z);
                let mut d1 = f32::MAX;
                let mut d2 = f32::MAX;
                for dy in -1..=1 {
                    let cy = yi + dy;
                    for dx in -1..=1 {
                        let cx = xi + dx;
                        let vec = cell_2d(seed, cx, cy);
                        let px = cx as f32 + vec.0 * *distance;
                        let py = cy as f32 + vec.1 * *distance;
                        let d = dist_fn.apply(px - x, py - z);
                        if d < d1 {
                            d2 = d1;
                            d1 = d;
                        } else if d < d2 {
                            d2 = d;
                        }
                    }
                }
                edge_fn.map_value(edge_fn.apply(d1, d2))
            }
            NoiseKind::White => val_coord_2d(seed, round(x), round(z)).abs(),
            NoiseKind::LegacyTemperature { frequency, power } => {
                let s = clamp(fast_sin(z * *frequency), -1.0, 1.0);
                let v = copy_sign(pow_int(s, *power), s);
                map(v, -1.0, 1.0, 2.0)
            }
            NoiseKind::LegacyMoisture { source, power } => {
                let n = source.compute(x, z, seed);
                if *power < 2 {
                    return n;
                }
                let centered = (n - 0.5) * 2.0;
                let v = copy_sign(pow_int(centered, *power), centered);
                map(v, -1.0, 1.0, 2.0)
            }
            NoiseKind::ShiftSeed { input, shift } => input.compute(x, z, seed.wrapping_add(*shift)),
            NoiseKind::Frequency {
                input,
                x_freq,
                z_freq,
            } => input.compute(x * *x_freq, z * *z_freq, seed),
            NoiseKind::Map {
                alpha: a,
                from,
                to,
                in_min,
                in_range,
            } => {
                let v = a.compute(x, z, seed);
                let t = if *in_range == 0.0 {
                    0.0
                } else {
                    (v - *in_min) / *in_range
                };
                let f = from.compute(x, z, seed);
                let hi = to.compute(x, z, seed);
                f + t * (hi - f)
            }
            NoiseKind::Clamp { input, min, max } => {
                let v = input.compute(x, z, seed);
                let lo = min.compute(x, z, seed);
                let hi = max.compute(x, z, seed);
                clamp(v, lo, hi)
            }
            NoiseKind::Invert {
                input,
                in_min,
                in_max,
            } => {
                let v = input.compute(x, z, seed);
                *in_max - clamp(v, *in_min, *in_max)
            }
            NoiseKind::Alpha { input, alpha: a } => {
                let v = input.compute(x, z, seed);
                v * *a + (1.0 - *a)
            }
            NoiseKind::Add { a, b, .. } => a.compute(x, z, seed) + b.compute(x, z, seed),
            NoiseKind::Mul { a, b, .. } => {
                let av = a.compute(x, z, seed);
                if av == 0.0 {
                    0.0
                } else {
                    av * b.compute(x, z, seed)
                }
            }
            NoiseKind::Min { a, b, .. } => a.compute(x, z, seed).min(b.compute(x, z, seed)),
            NoiseKind::Max { a, b, .. } => a.compute(x, z, seed).max(b.compute(x, z, seed)),
            NoiseKind::Power { input, power } => input.compute(x, z, seed).powf(*power),
            NoiseKind::PowerCurve {
                input,
                power,
                mid,
                min,
                max,
                range,
            } => {
                let v = input.compute(x, z, seed);
                let curved = if v >= *mid {
                    *mid + (v - *mid).powf(*power)
                } else {
                    *mid - (*mid - v).powf(*power)
                };
                map(curved, *min, *max, *range)
            }
            NoiseKind::Boost { input, iterations } => {
                let mut v = input.compute(x, z, seed);
                for _ in 0..*iterations {
                    v = v.powf(1.0 - v);
                }
                v
            }
            NoiseKind::Curve { input, interp } => interp.apply(input.compute(x, z, seed)),
            NoiseKind::Gradient {
                input,
                lower,
                upper,
                strength,
            } => {
                let v = input.compute(x, z, seed);
                if v > *upper {
                    v
                } else if v < *lower {
                    v.powf(1.0 - *strength)
                } else {
                    let a = 1.0 - (v - *lower) / (*upper - *lower);
                    v.powf(1.0 - *strength * a)
                }
            }
            NoiseKind::Blend {
                alpha: sel,
                lower,
                upper,
                blend_lower,
                blend_upper,
                blend_range,
                interp,
                ..
            } => {
                let a = sel.compute(x, z, seed);
                if a < *blend_lower {
                    lower.compute(x, z, seed)
                } else if a > *blend_upper {
                    upper.compute(x, z, seed)
                } else {
                    let t = interp.apply((a - *blend_lower) / *blend_range);
                    lerp(lower.compute(x, z, seed), upper.compute(x, z, seed), t)
                }
            }
            NoiseKind::Threshold {
                control,
                lower,
                upper,
                threshold,
                ..
            } => {
                if control.compute(x, z, seed) > *threshold {
                    upper.compute(x, z, seed)
                } else {
                    lower.compute(x, z, seed)
                }
            }
            NoiseKind::Steps {
                input,
                steps,
                slope_min,
                slope_max,
                slope_range,
                curve,
            } => {
                let v = input.compute(x, z, seed);
                if *slope_range <= 0.0 {
                    ((v * *steps) as i32) as f32 / *steps
                } else {
                    let nv = 1.0 - v;
                    let base = ((nv * *steps) as i32) as f32 / *steps;
                    let delta = nv - base;
                    let a = map(delta * *steps, *slope_min, *slope_max, *slope_range);
                    1.0 - lerp(base, nv, curve.apply(a))
                }
            }
            NoiseKind::Terrace {
                input,
                ramp,
                cliff,
                ramp_height,
                steps,
            } => {
                let v = clamp(input.compute(x, z, seed), 0.0, 0.999_999);
                let idx = (floor(v * steps.len() as f32) as usize).min(steps.len() - 1);
                let step = steps[idx];
                if idx == steps.len() - 1 || v < step.lower_bound {
                    return step.value;
                }
                let next = steps[idx + 1];
                if v > step.upper_bound {
                    return next.value;
                }
                let r = 1.0 - *ramp * 0.5;
                let c = 1.0 - *cliff * 0.5;
                let a = (v - step.lower_bound) / (step.upper_bound - step.lower_bound);
                let mut out = step.value;
                if a > r {
                    out += (next.value - out) * ((a - r) / (1.0 - r)) * *ramp_height;
                }
                if a > c {
                    out = lerp(out, next.value, (a - c) / (1.0 - c));
                }
                out
            }
            NoiseKind::AdvancedTerrace {
                source,
                modulation,
                mask,
                slope,
                blend_min,
                blend_max,
                blend_range,
                steps,
                octaves,
                denom,
            } => {
                let v = source.compute(x, z, seed);
                if v <= *blend_min {
                    return v;
                }
                let m = mask.compute(x, z, seed);
                if m == 0.0 {
                    return v;
                }
                let mut res = v;
                for i in 1..=*octaves {
                    let s = (*steps * i) as f32;
                    let stepped = round(res * s) as f32 / s;
                    res = stepped + (v - stepped) * *slope;
                }
                let mod_val = modulation.compute(x, z, seed);
                res = (res + mod_val) / *denom;
                let a = if v > *blend_max {
                    m
                } else {
                    ((v - *blend_min) / *blend_range) * m
                };
                lerp(v, res, a)
            }
            NoiseKind::ErosionNoise {
                input,
                seed: local_seed,
                octaves,
                strength,
                grid_size,
                amplitude,
                lacunarity,
                distance_falloff,
                blend_mode,
            } => {
                let value = input.compute(x, z, seed);
                let mut gain = 1.0f32;
                let mut dist = *grid_size;
                let mut sum = 0.0f32;
                let mut max_sum = 0.0f32;
                let mut sx = x;
                let mut sz = z;
                for _ in 0..*octaves {
                    let e = single_erosion(input, sx, sz, dist, *local_seed);
                    sum += e * gain;
                    max_sum += gain;
                    gain *= *amplitude;
                    dist *= *distance_falloff;
                    sx *= *lacunarity;
                    sz *= *lacunarity;
                }
                let erosion = sum / max_sum;
                let blend = match blend_mode {
                    ErosionBlendMode::Constant => 1.0 - *strength,
                    ErosionBlendMode::InputLinear => 1.0 - *strength * value,
                    ErosionBlendMode::OutputLinear => 1.0 - *strength * erosion,
                };
                lerp(erosion, value, blend)
            }
            NoiseKind::Warp { input, domain } => {
                let (wx, wz) = domain.warp(x, z, seed);
                input.compute(wx, wz, seed)
            }
        }
    }
}

const EROSION_GRID_CACHE_LEN: usize = 2048;
const EROSION_GRID_CACHE_MASK: usize = EROSION_GRID_CACHE_LEN - 1;

#[derive(Clone, Copy)]
struct ErosionGridEntry {
    input_ptr: usize,
    grid_bits: u32,
    px: i32,
    py: i32,
    val: f32,
}

impl Default for ErosionGridEntry {
    fn default() -> Self {
        Self {
            input_ptr: 0,
            grid_bits: 0,
            px: i32::MIN,
            py: i32::MIN,
            val: 0.0,
        }
    }
}

thread_local! {
    static EROSION_GRID_CACHE: RefCell<Vec<ErosionGridEntry>> =
        RefCell::new(vec![ErosionGridEntry::default(); EROSION_GRID_CACHE_LEN]);
}

/// Exact `ReTerraForged` 5x5 jittered-grid steepest-descent ridge erosion noise (`Erosion.java`),
/// accelerated with a bit-exact thread-local grid-point cache (~40x faster on mountain tiles).
fn single_erosion(input: &Noise, x: f32, y: f32, grid_size: f32, seed: i32) -> f32 {
    let pix = floor(x / grid_size);
    let piy = floor(y / grid_size);
    let input_ptr = Arc::as_ptr(&input.0) as usize;
    let grid_bits = grid_size.to_bits();

    let mut pts = [(0.0f32, 0.0f32); 25];
    let mut vals = [0.0f32; 25];

    EROSION_GRID_CACHE.with(|cache| {
        let mut table = cache.borrow_mut();
        for dy in -2..=2i32 {
            let py = piy + dy;
            let row = (dy + 2) as usize * 5;
            for dx in -2..=2i32 {
                let px = pix + dx;
                let idx = row + (dx + 2) as usize;
                let c = cell_2d(seed, px, py);
                let gx = (px as f32 + c.0) * grid_size;
                let gy = (py as f32 + c.1) * grid_size;
                pts[idx] = (gx, gy);

                let slot = (input_ptr
                    ^ (grid_bits as usize).wrapping_mul(17)
                    ^ (px as u32 as usize).wrapping_mul(1619)
                    ^ (py as u32 as usize).wrapping_mul(31337))
                    & EROSION_GRID_CACHE_MASK;
                let entry = &mut table[slot];
                if entry.input_ptr == input_ptr
                    && entry.grid_bits == grid_bits
                    && entry.px == px
                    && entry.py == py
                {
                    vals[idx] = entry.val;
                } else {
                    let v = input.compute(gx, gy, 0);
                    *entry = ErosionGridEntry {
                        input_ptr,
                        grid_bits,
                        px,
                        py,
                        val: v,
                    };
                    vals[idx] = v;
                }
            }
        }
    });

    let mut min_dist2 = f32::MAX;
    for dy1 in 1..=3usize {
        for dx1 in 1..=3usize {
            let a_idx = dy1 * 5 + dx1;
            let (ax, ay) = pts[a_idx];
            let mut best_v = f32::MAX;
            let mut best_b = a_idx;
            for ny in (dy1 - 1)..=(dy1 + 1) {
                for nx in (dx1 - 1)..=(dx1 + 1) {
                    let b_idx = ny * 5 + nx;
                    if vals[b_idx] < best_v {
                        best_v = vals[b_idx];
                        best_b = b_idx;
                    }
                }
            }
            let (bx, by) = pts[best_b];
            let abx = bx - ax;
            let aby = by - ay;
            let pax = x - ax;
            let pay = y - ay;
            let ab_len2 = abx * abx + aby * aby;
            let h = if ab_len2 == 0.0 {
                0.0
            } else {
                clamp((pax * abx + pay * aby) / ab_len2, 0.0, 1.0)
            };
            let rx = pax - abx * h;
            let ry = pay - aby * h;
            let sd2 = rx * rx + ry * ry;
            if sd2 < min_dist2 {
                min_dist2 = sd2;
            }
        }
    }

    clamp(min_dist2.sqrt() / grid_size, 0.0, 1.0)
}

/// Ergonomic builder helpers mirroring `ReTerraForged`'s `Noises.java`.
pub mod noises {
    use super::{
        Arc, CellLookup, DistanceFunction, Domain, EdgeFunction, ErosionBlendMode, Interpolation,
        Noise, NoiseKind, PERLIN_SIGNALS, SIMPLEX_SIGNALS, TerraceStep, clamp,
    };

    #[inline]
    #[must_use]
    pub fn freq_of(scale: i32) -> f32 {
        1.0 / scale.max(1) as f32
    }

    #[must_use]
    pub fn constant(v: f32) -> Noise {
        Noise(Arc::new(NoiseKind::Constant(v)))
    }

    #[must_use]
    pub fn shift_seed(input: Noise, shift: i32) -> Noise {
        Noise(Arc::new(NoiseKind::ShiftSeed { input, shift }))
    }

    #[must_use]
    pub fn frequency(input: Noise, x_freq: f32, z_freq: f32) -> Noise {
        Noise(Arc::new(NoiseKind::Frequency {
            input,
            x_freq,
            z_freq,
        }))
    }

    #[must_use]
    pub fn scale(input: Noise, scale: i32) -> Noise {
        let f = freq_of(scale);
        frequency(input, f, f)
    }

    #[must_use]
    pub fn perlin_full(
        seed: i32,
        scale_blocks: i32,
        octaves: i32,
        lacunarity: f32,
        gain: f32,
        use_24: bool,
    ) -> Noise {
        let sig = PERLIN_SIGNALS[(octaves.max(1) as usize).min(PERLIN_SIGNALS.len() - 1)];
        let mut max = 0.0f32;
        let mut amp = gain;
        for _ in 0..octaves {
            max += sig * amp;
            amp *= gain;
        }
        let base = Noise(Arc::new(NoiseKind::Perlin {
            seed,
            octaves,
            lacunarity,
            gain,
            interp: Interpolation::Curve3,
            min: -max,
            max,
            use_24,
        }));
        scale(base, scale_blocks)
    }

    #[must_use]
    pub fn perlin(seed: i32, scale_blocks: i32, octaves: i32) -> Noise {
        perlin_full(seed, scale_blocks, octaves, 2.0, 0.5, false)
    }

    #[must_use]
    pub fn perlin_lac(seed: i32, scale_blocks: i32, octaves: i32, lacunarity: f32) -> Noise {
        perlin_full(seed, scale_blocks, octaves, lacunarity, 0.5, false)
    }

    #[must_use]
    pub fn perlin2(seed: i32, scale_blocks: i32, octaves: i32) -> Noise {
        perlin_full(seed, scale_blocks, octaves, 2.0, 0.5, true)
    }

    #[must_use]
    pub fn perlin2_full(
        seed: i32,
        scale_blocks: i32,
        octaves: i32,
        lacunarity: f32,
        gain: f32,
    ) -> Noise {
        perlin_full(seed, scale_blocks, octaves, lacunarity, gain, true)
    }

    #[must_use]
    pub fn simplex_full(
        seed: i32,
        scale_blocks: i32,
        octaves: i32,
        lacunarity: f32,
        gain: f32,
        scaler: f32,
    ) -> Noise {
        let sig = SIMPLEX_SIGNALS[(octaves.max(1) as usize).min(SIMPLEX_SIGNALS.len() - 1)];
        let mut max = 0.0f32;
        let mut amp = 1.0f32;
        for _ in 0..octaves {
            max += amp * sig;
            amp *= gain;
        }
        let base = Noise(Arc::new(NoiseKind::Simplex {
            octaves,
            lacunarity,
            gain,
            scaler,
            min: -max,
            max,
        }));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn simplex(seed: i32, scale_blocks: i32, octaves: i32) -> Noise {
        simplex_full(seed, scale_blocks, octaves, 2.0, 0.5, 79.869_484)
    }

    #[must_use]
    pub fn simplex2(seed: i32, scale_blocks: i32, octaves: i32) -> Noise {
        simplex_full(seed, scale_blocks, octaves, 2.0, 0.5, 99.836_85)
    }

    #[must_use]
    pub fn perlin_ridge_full(
        seed: i32,
        scale_blocks: i32,
        octaves: i32,
        lacunarity: f32,
        gain: f32,
        invert_billow: bool,
    ) -> Noise {
        let oct = (octaves.max(1) as usize).min(30);
        let mut spectral = [0.0f32; 30];
        let mut freq = 1.0f32;
        for slot in spectral.iter_mut().take(oct) {
            *slot = freq.powf(-1.0);
            freq *= lacunarity;
        }
        let mut amp = 2.0f32;
        let mut max_bound = 0.0f32;
        let mut weight = 1.0f32;
        for &spec in spectral.iter().take(oct) {
            let s = weight;
            weight = clamp(s * amp, 0.0, 1.0);
            max_bound += s * spec;
            amp *= gain;
        }
        let base = Noise(Arc::new(NoiseKind::PerlinRidge {
            octaves: oct,
            lacunarity,
            gain,
            interp: Interpolation::Curve3,
            spectral,
            max_bound,
            invert_billow,
        }));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn perlin_ridge(seed: i32, scale_blocks: i32, octaves: i32) -> Noise {
        perlin_ridge_full(seed, scale_blocks, octaves, 2.0, 0.975, false)
    }

    #[must_use]
    pub fn billow(seed: i32, scale_blocks: i32, octaves: i32, lacunarity: f32, gain: f32) -> Noise {
        perlin_ridge_full(seed, scale_blocks, octaves, lacunarity, gain, true)
    }

    #[must_use]
    pub fn cubic(seed: i32, scale_blocks: i32, octaves: i32) -> Noise {
        let lacunarity = 2.0;
        let gain = 0.5;
        let mut sum = 0.0f32;
        let mut amp = 1.0f32;
        for _ in 0..octaves {
            sum += amp;
            amp *= gain;
        }
        let bound = 0.75 * sum;
        let base = Noise(Arc::new(NoiseKind::Cubic {
            octaves,
            lacunarity,
            gain,
            bound,
        }));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn worley(seed: i32, scale_blocks: i32) -> Noise {
        let base = Noise(Arc::new(NoiseKind::Worley {
            distance: 1.0,
            dist_fn: DistanceFunction::Euclidean,
            lookup: CellLookup::CellValue,
        }));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn worley_lookup(
        seed: i32,
        scale_blocks: i32,
        dist_fn: DistanceFunction,
        lookup: Noise,
    ) -> Noise {
        let base = Noise(Arc::new(NoiseKind::Worley {
            distance: 1.0,
            dist_fn,
            lookup: CellLookup::NoiseLookup(lookup),
        }));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn worley_edge(
        seed: i32,
        scale_blocks: i32,
        edge_fn: EdgeFunction,
        dist_fn: DistanceFunction,
    ) -> Noise {
        let base = Noise(Arc::new(NoiseKind::WorleyEdge {
            distance: 1.0,
            dist_fn,
            edge_fn,
        }));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn white(seed: i32, scale_blocks: i32) -> Noise {
        let base = Noise(Arc::new(NoiseKind::White));
        shift_seed(scale(base, scale_blocks), seed)
    }

    #[must_use]
    pub fn legacy_temperature(frequency_val: f32, power: i32) -> Noise {
        Noise(Arc::new(NoiseKind::LegacyTemperature {
            frequency: frequency_val,
            power,
        }))
    }

    #[must_use]
    pub fn legacy_moisture(source: Noise, power: i32) -> Noise {
        Noise(Arc::new(NoiseKind::LegacyMoisture { source, power }))
    }

    #[must_use]
    pub fn map_noise(alpha: Noise, from: Noise, to: Noise) -> Noise {
        let in_min = alpha.min_value();
        let in_range = alpha.max_value() - in_min;
        Noise(Arc::new(NoiseKind::Map {
            alpha,
            from,
            to,
            in_min,
            in_range,
        }))
    }

    #[must_use]
    pub fn map_range(alpha: Noise, from: f32, to: f32) -> Noise {
        map_noise(alpha, constant(from), constant(to))
    }

    #[must_use]
    pub fn clamp_noise(input: Noise, min: f32, max: f32) -> Noise {
        Noise(Arc::new(NoiseKind::Clamp {
            input,
            min: constant(min),
            max: constant(max),
        }))
    }

    /// RTF idiom: `clamp(in, lo, hi)` then `map(0.0, 1.0)`.
    #[must_use]
    pub fn clamp_map01(input: Noise, lo: f32, hi: f32) -> Noise {
        map_range(clamp_noise(input, lo, hi), 0.0, 1.0)
    }

    #[must_use]
    pub fn invert(input: Noise) -> Noise {
        let in_min = input.min_value();
        let in_max = input.max_value();
        Noise(Arc::new(NoiseKind::Invert {
            input,
            in_min,
            in_max,
        }))
    }

    #[must_use]
    pub fn alpha(input: Noise, a: f32) -> Noise {
        Noise(Arc::new(NoiseKind::Alpha { input, alpha: a }))
    }

    #[must_use]
    pub fn add(a: Noise, b: Noise) -> Noise {
        let min = a.min_value() + b.min_value();
        let max = a.max_value() + b.max_value();
        Noise(Arc::new(NoiseKind::Add { a, b, min, max }))
    }

    #[must_use]
    pub fn add_const(a: Noise, c: f32) -> Noise {
        add(a, constant(c))
    }

    #[must_use]
    pub fn mul(a: Noise, b: Noise) -> Noise {
        let min = a.min_value() * b.min_value();
        let max = a.max_value() * b.max_value();
        Noise(Arc::new(NoiseKind::Mul { a, b, min, max }))
    }

    #[must_use]
    pub fn mul_const(a: Noise, c: f32) -> Noise {
        mul(a, constant(c))
    }

    #[must_use]
    pub fn min(a: Noise, b: Noise) -> Noise {
        let min = a.min_value().min(b.min_value());
        let max = a.max_value().min(b.max_value());
        Noise(Arc::new(NoiseKind::Min { a, b, min, max }))
    }

    #[must_use]
    pub fn max(a: Noise, b: Noise) -> Noise {
        let min = a.min_value().max(b.min_value());
        let max = a.max_value().max(b.max_value());
        Noise(Arc::new(NoiseKind::Max { a, b, min, max }))
    }

    #[must_use]
    pub fn pow(input: Noise, power: f32) -> Noise {
        Noise(Arc::new(NoiseKind::Power { input, power }))
    }

    #[must_use]
    pub fn pow_curve(input: Noise, power: f32) -> Noise {
        let in_min = input.min_value();
        let in_max = input.max_value();
        let mid = f32::midpoint(in_min, in_max);
        let min = mid - (mid - in_min).powf(power);
        let max = mid + (in_max - mid).powf(power);
        Noise(Arc::new(NoiseKind::PowerCurve {
            input,
            power,
            mid,
            min,
            max,
            range: max - min,
        }))
    }

    #[must_use]
    pub fn boost(input: Noise, iterations: i32) -> Noise {
        let mapped = map_range(input, 0.0, 1.0);
        Noise(Arc::new(NoiseKind::Boost {
            input: mapped,
            iterations: iterations.max(1),
        }))
    }

    #[must_use]
    pub fn curve(input: Noise, interp: Interpolation) -> Noise {
        Noise(Arc::new(NoiseKind::Curve { input, interp }))
    }

    #[must_use]
    pub fn gradient(input: Noise, lower: f32, upper: f32, strength: f32) -> Noise {
        Noise(Arc::new(NoiseKind::Gradient {
            input,
            lower,
            upper,
            strength,
        }))
    }

    #[must_use]
    pub fn blend(
        alpha: Noise,
        lower: Noise,
        upper: Noise,
        mid: f32,
        range: f32,
        interp: Interpolation,
    ) -> Noise {
        let a_min = alpha.min_value();
        let a_max = alpha.max_value();
        let m = a_min + (a_max - a_min) * mid;
        let blend_lower = a_min.max(m - range * 0.5);
        let blend_upper = a_max.min(m + range * 0.5);
        let blend_range = (blend_upper - blend_lower).max(1e-6);
        let min = lower.min_value().min(upper.min_value());
        let max = lower.max_value().max(upper.max_value());
        Noise(Arc::new(NoiseKind::Blend {
            alpha,
            lower,
            upper,
            blend_lower,
            blend_upper,
            blend_range,
            interp,
            min,
            max,
        }))
    }

    #[must_use]
    pub fn threshold(control: Noise, lower: Noise, upper: Noise, threshold: f32) -> Noise {
        let min = lower.min_value().min(upper.min_value());
        let max = lower.max_value().max(upper.max_value());
        Noise(Arc::new(NoiseKind::Threshold {
            control,
            lower,
            upper,
            threshold,
            min,
            max,
        }))
    }

    #[must_use]
    pub fn steps(
        input: Noise,
        steps: i32,
        slope_min: f32,
        slope_max: f32,
        curve: Interpolation,
    ) -> Noise {
        Noise(Arc::new(NoiseKind::Steps {
            input,
            steps: steps as f32,
            slope_min,
            slope_max,
            slope_range: slope_max - slope_min,
            curve,
        }))
    }

    #[must_use]
    pub fn terrace(
        input: Noise,
        ramp: f32,
        cliff: f32,
        ramp_height: f32,
        blend_range: f32,
        step_count: usize,
    ) -> Noise {
        let count = step_count.max(2);
        let spacing = (input.max_value() - input.min_value()) / (count - 1) as f32;
        let mut steps = Vec::with_capacity(count);
        for i in 0..count {
            let value = i as f32 * spacing;
            let bound = (spacing - spacing * blend_range) * 0.5;
            steps.push(TerraceStep {
                value,
                lower_bound: value - bound,
                upper_bound: value + bound,
            });
        }
        Noise(Arc::new(NoiseKind::Terrace {
            input,
            ramp,
            cliff,
            ramp_height,
            steps,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn advanced_terrace(
        source: Noise,
        modulation: Noise,
        mask: Noise,
        slope: f32,
        blend_min: f32,
        blend_max: f32,
        steps: i32,
        octaves: i32,
    ) -> Noise {
        let denom = (source.max_value() + modulation.max_value()).max(1e-6);
        let blend_range = (blend_max - blend_min).max(1e-6);
        Noise(Arc::new(NoiseKind::AdvancedTerrace {
            source,
            modulation,
            mask,
            slope,
            blend_min,
            blend_max,
            blend_range,
            steps,
            octaves,
            denom,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn erosion_noise(
        input: Noise,
        seed: i32,
        octaves: i32,
        strength: f32,
        grid_size: f32,
        amplitude: f32,
        lacunarity: f32,
        distance_falloff: f32,
        blend_mode: ErosionBlendMode,
    ) -> Noise {
        Noise(Arc::new(NoiseKind::ErosionNoise {
            input,
            seed,
            octaves,
            strength,
            grid_size,
            amplitude,
            lacunarity,
            distance_falloff,
            blend_mode,
        }))
    }

    #[must_use]
    pub fn warp(input: Noise, domain: Domain) -> Noise {
        Noise(Arc::new(NoiseKind::Warp { input, domain }))
    }

    #[must_use]
    pub fn domain_perlin(seed: i32, scale_blocks: i32, octaves: i32, strength: f32) -> Domain {
        Domain::domain_warp(
            perlin(seed, scale_blocks, octaves),
            perlin(seed.wrapping_add(1), scale_blocks, octaves),
            constant(strength),
        )
    }

    #[must_use]
    pub fn warp_perlin(
        input: Noise,
        seed: i32,
        scale_blocks: i32,
        octaves: i32,
        strength: f32,
    ) -> Noise {
        warp(input, domain_perlin(seed, scale_blocks, octaves, strength))
    }

    #[must_use]
    pub fn horizontal(input: Noise, h_scale: f32) -> Noise {
        if (h_scale - 1.0).abs() < 1e-6 {
            input
        } else {
            let f = 1.0 / h_scale.max(0.01);
            frequency(input, f, f)
        }
    }
}
