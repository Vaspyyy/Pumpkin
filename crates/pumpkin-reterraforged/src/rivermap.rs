//! Exact `ReTerraForged` 0.0.36 branching river network, lake, and wetland generator
//! (`worldgen/cell/rivermap/*`).

use crate::cell::{Cell, ControlPoints, JavaRandom, Levels, TerrainType};
use crate::continent::AdvancedContinent;
use crate::noise::{
    Domain, Noise, PI2, SCurve, clamp, fast_cos, fast_sin, lerp, map, noises, round,
    single_simplex2,
};
use crate::preset::{LakeSettings, RiverProfile, RiverSettings, WetlandSettings};

const VALLEY_WIDTH: f32 = 275.0;
const MAIN_VALLEY: (f32, f32) = (0.8, 0.7);
const FORK_VALLEY: (f32, f32) = (0.4, 0.75);
const FORK_ANGLE: (f32, f32) = (0.075, 0.115);
const MAIN_SPACING: (f32, f32) = (0.1, 0.25);
const FORK_SPACING: (f32, f32) = (0.25, 0.25);
const OVERLAP_EXTEND: f32 = 250.0;

#[inline]
fn next_variance(rng: &mut JavaRandom, var: (f32, f32)) -> f32 {
    var.0 + rng.next_float() * var.1
}

#[inline]
fn dist_sq(x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    dx * dx + dy * dy
}

#[inline]
fn distance_on_line(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let l2 = dx * dx + dy * dy;
    if l2 == 0.0 {
        0.0
    } else {
        ((x - ax) * dx + (y - ay) * dy) / l2
    }
}

#[inline]
fn ccw(ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    (cy - ay) * (bx - ax) > (by - ay) * (cx - ax)
}

#[inline]
fn segments_intersect(a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)) -> bool {
    ccw(a.0, a.1, c.0, c.1, d.0, d.1) != ccw(b.0, b.1, c.0, c.1, d.0, d.1)
        && ccw(a.0, a.1, b.0, b.1, c.0, c.1) != ccw(a.0, a.1, b.0, b.1, d.0, d.1)
}

#[derive(Clone, Copy, Debug)]
pub struct Boundsf {
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

impl Boundsf {
    const EMPTY: Self = Self {
        min_x: f32::INFINITY,
        min_y: f32::INFINITY,
        max_x: f32::NEG_INFINITY,
        max_y: f32::NEG_INFINITY,
    };

    #[inline]
    fn record(&mut self, x: f32, y: f32) {
        if x < self.min_x {
            self.min_x = x;
        }
        if x > self.max_x {
            self.max_x = x;
        }
        if y < self.min_y {
            self.min_y = y;
        }
        if y > self.max_y {
            self.max_y = y;
        }
    }

    #[inline]
    #[must_use]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }
}

#[derive(Clone, Copy, Debug)]
struct RangeF {
    min: f32,
    max: f32,
}

impl RangeF {
    #[inline]
    const fn new(min: f32, max: f32) -> Self {
        Self { min, max }
    }
}

#[derive(Clone, Copy, Debug)]
struct RiverConfig {
    order: i32,
    fade: f32,
    bed_height: f32,
    min_bank_height: f32,
    max_bank_height: f32,
    bed_width: i32,
    bank_width: i32,
    valley_width: f32,
}

impl RiverConfig {
    fn from_profile(profile: &RiverProfile, levels: Levels, order: i32, valley_width: f32) -> Self {
        Self {
            order,
            fade: profile.fade,
            bed_height: levels.water(-profile.bed_depth),
            min_bank_height: levels.ground(profile.min_bank_height),
            max_bank_height: levels.ground(profile.max_bank_height),
            bed_width: profile.bed_width,
            bank_width: profile.bank_width,
            valley_width,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct River {
    x1: f32,
    z1: f32,
    x2: f32,
    z2: f32,
    dx: f32,
    dz: f32,
    ndx: f32,
    ndz: f32,
    norm_x: f32,
    norm_z: f32,
    length: f32,
    min_x: f32,
    min_z: f32,
    max_x: f32,
    max_z: f32,
}

impl River {
    fn new(x1: f32, z1: f32, x2: f32, z2: f32) -> Self {
        let dx = x2 - x1;
        let dz = z2 - z1;
        let length = dx.hypot(dz).max(1e-4);
        let ndx = dx / length;
        let ndz = dz / length;
        let pad = 2.0 * VALLEY_WIDTH;
        Self {
            x1,
            z1,
            x2,
            z2,
            dx,
            dz,
            ndx,
            ndz,
            norm_x: ndz,
            norm_z: -ndx,
            length,
            min_x: x1.min(x2) - pad,
            min_z: z1.min(z2) - pad,
            max_x: x1.max(x2) + pad,
            max_z: z1.max(z2) + pad,
        }
    }

    #[inline]
    fn pos(&self, t: f32) -> (f32, f32) {
        (self.x1 + self.dx * t, self.z1 + self.dz * t)
    }

    #[inline]
    fn get_distance2(&self, x: f32, z: f32, t: f32) -> f32 {
        if t <= 0.0 {
            dist_sq(x, z, self.x1, self.z1)
        } else if t >= 1.0 {
            dist_sq(x, z, self.x2, self.z2)
        } else {
            dist_sq(x, z, self.x1 + t * self.dx, self.z1 + t * self.dz)
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RiverWarp {
    seed: i32,
    lower: f32,
    upper: f32,
    frequency: f32,
    scale: f32,
}

impl RiverWarp {
    fn create(lower: f32, upper: f32, rng: &mut JavaRandom) -> Self {
        let scale = 125.0 + rng.next_int_bound(50) as f32;
        let frequency = 5.0e-4 + rng.next_float() * 5.0e-4;
        let seed = rng.next_int();
        Self {
            seed,
            lower,
            upper,
            frequency,
            scale,
        }
    }

    fn create_child(&self, lower: f32, upper: f32, factor: f32, rng: &mut JavaRandom) -> Self {
        Self {
            seed: rng.next_int(),
            lower,
            upper,
            frequency: self.frequency * factor,
            scale: self.scale * factor,
        }
    }

    #[inline]
    fn test(t: f32) -> bool {
        (0.0..=1.0).contains(&t)
    }

    #[inline]
    fn get_offset(&self, x: f32, z: f32, t: f32, river: &River) -> (f32, f32) {
        let alpha1 = if !(0.0..=1.0).contains(&t) {
            0.0
        } else if t < self.lower {
            t / self.lower
        } else if t > self.upper {
            (1.0 - t) / (1.0 - self.upper)
        } else {
            1.0
        };

        let noise = single_simplex2(x * self.frequency, z * self.frequency, self.seed);
        let macro_amp = noise * (alpha1 * self.scale);
        let mut dx = river.norm_x * macro_amp;
        let mut dz = river.norm_z * macro_amp;

        let alpha2 = map(t, 0.0, 0.075, 0.075);
        let factor = river.length * 4.0e-4;
        let wiggle_freq = 8.0 * factor;
        let wiggle_dist = clamp(alpha2 * 25.0 * factor, 2.0, 45.0);
        let rads = noise + t * PI2 * wiggle_freq;
        dx += fast_cos(rads) * river.norm_x * wiggle_dist;
        dz += fast_sin(rads) * river.norm_z * wiggle_dist;
        (dx, dz)
    }
}

#[derive(Clone, Copy, Debug)]
struct RiverCarver {
    config: RiverConfig,
    fade: f32,
    bed_width: RangeF,
    banks_width: RangeF,
    valley_width: RangeF,
    bed_depth: RangeF,
    banks_depth: RangeF,
    water_line: f32,
    valley_slope: f32,
    valley_reach2: f32,
    valley_follows_meanders: bool,
    river: River,
    warp: RiverWarp,
    valley_curve: SCurve,
}

impl RiverCarver {
    #[allow(clippy::too_many_arguments)]
    fn new(
        river: River,
        warp: RiverWarp,
        config: RiverConfig,
        levels: Levels,
        valley_size: f32,
        valley_curve: SCurve,
        valley_slope: f32,
        valley_follows_meanders: bool,
    ) -> Self {
        let scaled_valley = valley_size * config.valley_width;
        let valley_sq = scaled_valley * scaled_valley;
        let reach = 2.0 * scaled_valley;
        Self {
            config,
            fade: config.fade,
            bed_width: RangeF::new(0.25, (config.bed_width * config.bed_width) as f32),
            banks_width: RangeF::new(1.5625, (config.bank_width * config.bank_width) as f32),
            valley_width: RangeF::new(valley_sq, valley_sq),
            bed_depth: RangeF::new(levels.water, config.bed_height),
            banks_depth: RangeF::new(config.min_bank_height, config.max_bank_height),
            water_line: levels.water,
            valley_slope,
            valley_reach2: reach * reach,
            valley_follows_meanders,
            river,
            warp,
            valley_curve,
        }
    }

    #[inline]
    fn get_scaled_size(&self, t: f32, range: RangeF) -> f32 {
        if t < 0.0 || range.min == range.max {
            range.min
        } else if t > 1.0 || t >= self.fade {
            range.max
        } else {
            lerp(range.min, range.max, t / self.fade)
        }
    }

    #[inline]
    fn get_distance_alpha(&self, t: f32, d2: f32, range: RangeF) -> f32 {
        let s2 = self.get_scaled_size(t, range);
        if d2 >= s2 { 0.0 } else { 1.0 - d2 / s2 }
    }

    fn create_fork_config(&self, offset: f32, levels: Levels) -> RiverConfig {
        let bed_height = self.get_scaled_size(offset, self.bed_depth);
        let bed_width = round(self.get_scaled_size(offset, self.bed_width).sqrt() * 0.75).max(1);
        let bank_width =
            round(self.get_scaled_size(offset, self.banks_width).sqrt() * 0.75).max(bed_width + 1);
        let min_bank_lvl =
            (levels.scale_i32(self.config.min_bank_height) - 1).max(levels.ground_level);
        let max_bank_lvl = (levels.scale_i32(self.config.max_bank_height) - 1).max(min_bank_lvl);
        RiverConfig {
            order: self.config.order + 1,
            fade: self.config.fade,
            bed_height,
            min_bank_height: levels.scale_f32(min_bank_lvl),
            max_bank_height: levels.scale_f32(max_bank_lvl),
            bed_width,
            bank_width,
            valley_width: self.config.valley_width,
        }
    }

    fn extra_bounds(&self) -> f32 {
        if self.valley_slope > 0.0 {
            (self.valley_reach2.sqrt() - 412.5).max(0.0)
        } else {
            0.0
        }
    }

    fn tag(&self, cell: &mut Cell, bed_height: f32) {
        if !cell.terrain.overrides_river()
            || (cell.height >= bed_height && cell.height <= self.water_line)
        {
            cell.erosion_mask = true;
            if cell.height <= self.water_line {
                cell.terrain = TerrainType::River;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn carve(&self, cell: &mut Cell, px: f32, pz: f32, pt: f32, x: f32, z: f32, t: f32) {
        let d2 = self.river.get_distance2(x, z, t);
        let pd2 = self.river.get_distance2(px, pz, pt);
        let valley_d2 = if self.valley_follows_meanders {
            d2
        } else {
            d2.min(pd2)
        };

        if self.valley_slope > 0.0 && valley_d2 < self.valley_reach2 {
            let max_h =
                self.get_scaled_size(t, self.banks_depth) + self.valley_slope * valley_d2.sqrt();
            let above = cell.height - max_h;
            if above > 0.0 {
                let s = clamp(
                    ((valley_d2 / self.valley_reach2).sqrt() - 0.5) * 2.0,
                    0.0,
                    1.0,
                );
                let w = 1.0 - s * s * (3.0 - 2.0 * s);
                cell.height -= above * w;
            }
        }

        let mut valley_alpha = self.get_distance_alpha(pt, valley_d2, self.valley_width);
        if valley_alpha == 0.0 {
            return;
        }

        let bank_height = self.get_scaled_size(t, self.banks_depth);
        valley_alpha = self.valley_curve.apply(valley_alpha);
        cell.river_mask = cell.river_mask.min(1.0 - valley_alpha);
        cell.height = lerp(cell.height, bank_height, valley_alpha).min(cell.height);

        // Coast estuary mouth widening
        let m = map(cell.continent_edge, 0.0, 0.5, 0.5);
        let mouth_modifier = m * m;
        let bed_height = self.get_scaled_size(t, self.bed_depth);

        let banks_alpha = self.get_distance_alpha(t, d2 * mouth_modifier, self.banks_width);
        if banks_alpha != 0.0 {
            if cell.height > bed_height {
                cell.height = lerp(cell.height, bed_height, banks_alpha).min(cell.height);
                self.tag(cell, bed_height);
            }
            let bed_alpha = self.get_distance_alpha(t, d2, self.bed_width);
            if bed_alpha != 0.0 && cell.height > bed_height {
                cell.height = lerp(cell.height, bed_height, bed_alpha);
                self.tag(cell, bed_height);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Lake {
    center_x: f32,
    center_z: f32,
    radius_sq: f32,
    valley: f32,
    valley2: f32,
    valley_dist2: f32,
    depth: f32,
    bank_min: f32,
    bank_max: f32,
    bank_alpha_min: f32,
    bank_alpha_max: f32,
    bank_alpha_range: f32,
}

impl Lake {
    fn new(
        center_x: f32,
        center_z: f32,
        radius: f32,
        valley_width: f32,
        settings: &LakeSettings,
        levels: Levels,
    ) -> Self {
        let radius_sq = radius * radius;
        let valley = radius.max(VALLEY_WIDTH * valley_width);
        let valley2 = valley * valley;
        let valley_dist2 = (valley2 - radius_sq).max(1e-6);
        let depth = levels.water(-settings.depth);
        let bank_min = levels.water(settings.min_bank_height);
        let bank_max = levels.water(settings.max_bank_height);
        let bank_alpha_min = bank_min;
        let bank_alpha_max = (bank_min + 0.275).min(1.0);
        let bank_alpha_range = (bank_alpha_max - bank_alpha_min).max(1e-6);
        Self {
            center_x,
            center_z,
            radius_sq,
            valley,
            valley2,
            valley_dist2,
            depth,
            bank_min,
            bank_max,
            bank_alpha_min,
            bank_alpha_max,
            bank_alpha_range,
        }
    }

    fn apply(&self, cell: &mut Cell, lx: f32, lz: f32) {
        let d2 = dist_sq(lx, lz, self.center_x, self.center_z);
        if d2 > self.valley2 {
            return;
        }
        let bank_height = lerp(
            self.bank_min,
            self.bank_max,
            map(
                cell.height,
                self.bank_alpha_min,
                self.bank_alpha_max,
                self.bank_alpha_range,
            ),
        );
        if d2 <= self.radius_sq {
            cell.height = cell.height.min(bank_height);
            if d2 < self.radius_sq {
                let depth_alpha = clamp(1.0 - d2 / self.radius_sq, 0.0, 1.0);
                let lake_depth = cell.height.min(self.depth);
                cell.height = lerp(cell.height, lake_depth, depth_alpha);
                cell.terrain = TerrainType::Lake;
                cell.river_mask = cell.river_mask.min(1.0 - depth_alpha);
            }
        } else if cell.height >= bank_height {
            let valley_alpha = clamp(1.0 - (d2 - self.radius_sq) / self.valley_dist2, 0.0, 1.0);
            cell.height = lerp(cell.height, bank_height, valley_alpha);
            cell.river_mask *= 1.0 - valley_alpha;
            cell.river_mask = cell.river_mask.min(1.0 - valley_alpha);
        }
    }
}

#[derive(Clone, Debug)]
struct Wetland {
    ax: f32,
    az: f32,
    bx: f32,
    bz: f32,
    radius: f32,
    radius2: f32,
    bed: f32,
    banks: f32,
    mound_min: f32,
    mound_max: f32,
    mound_variance: f32,
    mound_shape: Noise,
    mound_height: Noise,
    terrain_edge: Noise,
}

impl Wetland {
    fn new(mut seed: i32, ax: f32, az: f32, bx: f32, bz: f32, radius: f32, levels: Levels) -> Self {
        let bed = levels.water(-1) - 0.5 / levels.world_height as f32;
        let banks = levels.ground(3);
        let mound_min = levels.water(1);
        let mound_max = levels.water(2);
        seed = seed.wrapping_add(1);
        let mound_shape = noises::clamp_map01(noises::perlin(seed, 10, 1), 0.3, 0.6);
        seed = seed.wrapping_add(1);
        let mound_height = noises::clamp_map01(noises::simplex(seed, 20, 1), 0.0, 0.3);
        seed = seed.wrapping_add(1);
        let terrain_edge = noises::map_range(
            noises::clamp_noise(noises::perlin(seed, 8, 1), 0.2, 0.8),
            0.0,
            0.9,
        );
        Self {
            ax,
            az,
            bx,
            bz,
            radius,
            radius2: radius * radius,
            bed,
            banks,
            mound_min,
            mound_max,
            mound_variance: mound_max - mound_min,
            mound_shape,
            mound_height,
            terrain_edge,
        }
    }

    fn apply(&self, cell: &mut Cell, x: f32, z: f32, rx: f32, rz: f32) {
        if cell.height < self.bed {
            return;
        }
        let t = distance_on_line(x, z, self.ax, self.az, self.bx, self.bz);
        let d2 = if t <= 0.0 {
            dist_sq(x, z, self.ax, self.az)
        } else if t >= 1.0 {
            dist_sq(x, z, self.bx, self.bz)
        } else {
            dist_sq(
                x,
                z,
                self.ax + t * (self.bx - self.ax),
                self.az + t * (self.bz - self.az),
            )
        };
        if d2 > self.radius2 {
            return;
        }
        let dist = 1.0 - d2 / self.radius2;
        if dist <= 0.0 {
            return;
        }
        let valley_alpha = map(dist, 0.0, 0.65, 0.65);
        if cell.height > self.banks {
            cell.height = lerp(cell.height, self.banks, valley_alpha);
        }
        let pools_alpha = map(dist, 0.65, 0.7, 0.05);
        if cell.height > self.bed && cell.height <= self.banks {
            cell.height = lerp(cell.height, self.bed, pools_alpha);
        }
        if pools_alpha >= 1.0 {
            cell.erosion_mask = true;
        }
        if dist > 0.65 && pools_alpha > self.terrain_edge.compute(rx, rz, 0) {
            cell.terrain = TerrainType::Wetland;
        }
        if cell.height >= self.bed && cell.height < self.mound_max {
            let shape_alpha = self.mound_shape.compute(rx, rz, 0) * pools_alpha;
            let mounds =
                self.mound_min + self.mound_height.compute(rx, rz, 0) * self.mound_variance;
            cell.height = lerp(cell.height, mounds, shape_alpha);
        }
        cell.river_mask = cell.river_mask.min(1.0 - valley_alpha);
    }
}

#[derive(Clone, Debug)]
struct Network {
    carver: RiverCarver,
    lakes: Vec<Lake>,
    wetlands: Vec<Wetland>,
    children: Vec<Self>,
    bounds: Boundsf,
}

impl Network {
    fn record_bounds(&self, bounds: &mut Boundsf) {
        let extra = self.carver.extra_bounds();
        let r = &self.carver.river;
        bounds.record(r.min_x - extra, r.min_z - extra);
        bounds.record(r.max_x + extra, r.max_z + extra);
        for lake in &self.lakes {
            let pad = lake.valley * 1.2;
            bounds.record(lake.center_x - pad, lake.center_z - pad);
            bounds.record(lake.center_x + pad, lake.center_z + pad);
        }
        for w in &self.wetlands {
            bounds.record(w.ax.min(w.bx) - w.radius, w.az.min(w.bz) - w.radius);
            bounds.record(w.ax.max(w.bx) + w.radius, w.az.max(w.bz) + w.radius);
        }
        for child in &self.children {
            child.record_bounds(bounds);
        }
    }

    fn finalize_root(mut self) -> Self {
        let mut b = Boundsf::EMPTY;
        self.record_bounds(&mut b);
        self.bounds = b;
        self
    }

    fn overlaps_candidate(&self, candidate: &River, parent_ptr: *const Self) -> bool {
        let r = &self.carver.river;
        let is_parent = std::ptr::eq(self, parent_ptr);
        if is_parent {
            let ax = candidate.x1 - candidate.ndx * OVERLAP_EXTEND;
            let az = candidate.z1 - candidate.ndz * OVERLAP_EXTEND;
            let bx = candidate.x1 + candidate.dx * 0.5;
            let bz = candidate.z1 + candidate.dz * 0.5;
            if segments_intersect((ax, az), (bx, bz), (r.x1, r.z1), (r.x2, r.z2)) {
                return true;
            }
        } else {
            let ec = clamp(OVERLAP_EXTEND / candidate.length, 0.0, 1.0);
            let er = clamp(OVERLAP_EXTEND / r.length, 0.0, 1.0);
            let ax = candidate.x1 - candidate.dx * ec;
            let az = candidate.z1 - candidate.dz * ec;
            let bx = candidate.x2 + candidate.dx * ec;
            let bz = candidate.z2 + candidate.dz * ec;
            let cx = r.x1 - r.dx * er;
            let cz = r.z1 - r.dz * er;
            let dx = r.x2 + r.dx * er;
            let dz = r.z2 + r.dz * er;
            if segments_intersect((ax, az), (bx, bz), (cx, cz), (dx, dz)) {
                return true;
            }
        }
        self.children
            .iter()
            .any(|c| c.overlaps_candidate(candidate, parent_ptr))
    }

    fn carve(&self, cell: &mut Cell, x: f32, z: f32, nx: f32, nz: f32) {
        let r = &self.carver.river;
        let pt = distance_on_line(x, z, r.x1, r.z1, r.x2, r.z2);
        let px = x;
        let pz = z;
        let mut t = pt;
        let mut wx = x;
        let mut wz = z;
        if RiverWarp::test(pt) {
            let (ox, oz) = self.carver.warp.get_offset(x, z, pt, r);
            wx += ox;
            wz += oz;
            t = distance_on_line(wx, wz, r.x1, r.z1, r.x2, r.z2);
        }
        self.carver.carve(cell, px, pz, pt, wx, wz, t);
        for w in &self.wetlands {
            w.apply(cell, wx + nx, wz + nz, wx, wz);
        }
        for l in &self.lakes {
            l.apply(cell, wx + nx, wz + nz);
        }
        for child in &self.children {
            child.carve(cell, wx, wz, nx, nz);
        }
    }
}

/// Complete river/lake/wetland network for one continent (`Rivermap.java`).
#[derive(Clone, Debug)]
pub struct Rivermap {
    pub cx: i32,
    pub cz: i32,
    lake_warp: Domain,
    river_warp: Domain,
    networks: Vec<Network>,
}

impl Rivermap {
    pub fn apply(&self, cell: &mut Cell, x: f32, z: f32) {
        let (rx, rz) = self.river_warp.warp(x, z, 0);
        let (lx, lz) = self.lake_warp.get_offsets(rx, rz, 0);
        for net in &self.networks {
            if net.bounds.contains(rx, rz) {
                net.carve(cell, rx, rz, lx, lz);
            }
        }
    }

    #[must_use]
    pub const fn network_count(&self) -> usize {
        self.networks.len()
    }
}

/// Exact port of `ReTerraForged` `SimpleRiverGenerator`.
pub struct SimpleRiverGenerator {
    seed_base: i64,
    river_count: i32,
    branch_size_from_main: bool,
    valley_width: f32,
    valley_slope: f32,
    valley_follows_meanders: bool,
    gorge_chance_pct: i32,
    control_points: ControlPoints,
    levels: Levels,
    main_config: RiverConfig,
    fork_config: RiverConfig,
    lake_settings: LakeSettings,
    wetland_settings: WetlandSettings,
}

impl SimpleRiverGenerator {
    #[must_use]
    pub fn new(
        root_seed: i32,
        _continent_scale: i32,
        control_points: ControlPoints,
        settings: &RiverSettings,
        levels: Levels,
    ) -> Self {
        let main_config =
            RiverConfig::from_profile(&settings.main_rivers, levels, 0, settings.valley_width);
        let fork_config =
            RiverConfig::from_profile(&settings.branch_rivers, levels, 1, settings.valley_width);
        Self {
            seed_base: i64::from(root_seed.wrapping_add(settings.seed_offset)),
            river_count: settings.river_count.max(0),
            branch_size_from_main: settings.branch_size_from_main,
            valley_width: settings.valley_width,
            valley_slope: settings.valley_slope_gradient() * levels.unit,
            valley_follows_meanders: settings.valley_follows_meanders,
            gorge_chance_pct: settings.gorge_chance_percent(),
            control_points,
            levels,
            main_config,
            fork_config,
            lake_settings: settings.lakes,
            wetland_settings: settings.wetlands,
        }
    }

    fn get_valley_type(&self, rng: &mut JavaRandom) -> SCurve {
        let v = rng.next_int_bound(100);
        let gorges = 5 + self.gorge_chance_pct;
        let narrow = gorges + round((95 - self.gorge_chance_pct) as f32 * 20.0 / 70.0);
        if v < 5 {
            SCurve::new(0.4, 1.0)
        } else if v < gorges {
            SCurve::new(4.0, 5.0)
        } else if v < narrow {
            SCurve::new(3.0, 0.25)
        } else {
            SCurve::new(2.0, -0.5)
        }
    }

    fn add_lake(&self, node: &mut Network, rng: &mut JavaRandom) {
        if rng.next_float() > self.lake_settings.chance {
            return;
        }
        let size = self.lake_settings.size_min as f32
            + rng.next_float() * (self.lake_settings.size_max - self.lake_settings.size_min) as f32;
        let t = if self.lake_settings.max_start_distance > self.lake_settings.min_start_distance {
            self.lake_settings.min_start_distance
                + rng.next_float()
                    * (self.lake_settings.max_start_distance
                        - self.lake_settings.min_start_distance)
        } else {
            self.lake_settings.min_start_distance
        };
        let (cx, cz) = if t == 0.0 {
            (node.carver.river.x1, node.carver.river.z1)
        } else {
            node.carver.river.pos(t)
        };
        let size2 = size * size;
        for other in &node.lakes {
            if dist_sq(cx, cz, other.center_x, other.center_z) < other.radius_sq + size2 {
                return;
            }
        }
        node.lakes.push(Lake::new(
            cx,
            cz,
            size,
            self.valley_width,
            &self.lake_settings,
            self.levels,
        ));
    }

    fn generate_wetlands(&self, node: &mut Network, rng: &mut JavaRandom) {
        let skip_size = round((1.0 - self.wetland_settings.chance) * 10.0).max(1);
        if rng.next_int_bound(skip_size) == 0 {
            let w = 50.0 + rng.next_float() * 150.0;
            let l = self.wetland_settings.size_min as f32
                + rng.next_float() * self.wetland_settings.size_max as f32;
            let start_pos = rng.next_float() * 0.75;
            let end_pos = start_pos + rng.next_float() * (l / node.carver.river.length);
            let (ax, az) = node.carver.river.pos(start_pos);
            let (bx, bz) = node.carver.river.pos(end_pos);
            let seed = rng.next_int();
            node.wetlands
                .push(Wetland::new(seed, ax, az, bx, bz, w, self.levels));
        }
        for child in &mut node.children {
            self.generate_wetlands(child, rng);
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn generate_forks(
        &self,
        continent: &AdvancedContinent,
        roots: &mut [Network],
        root_idx: usize,
        path: &[usize],
        spacing: (f32, f32),
        rng: &mut JavaRandom,
        depth: i32,
    ) {
        if depth > 2 {
            return;
        }
        let parent_ref = get_node(roots, root_idx, path);
        let parent_river = parent_ref.carver.river;
        let parent_warp = parent_ref.carver.warp;
        let parent_carver = parent_ref.carver;
        let parent_ptr: *const Network = parent_ref;

        let length = 0.44 * parent_river.length;
        if length < 300.0 {
            return;
        }

        let mut direction: f32 = if rng.next_boolean() { 1.0 } else { -1.0 };
        let mut offset = 0.25f32;
        while offset < 0.9 {
            direction = -direction;
            let parent_angle = parent_river.dx.atan2(parent_river.dz);
            let angle = parent_angle + direction * PI2 * next_variance(rng, FORK_ANGLE);
            let dx = angle.sin();
            let dz = angle.cos();
            let (x1, z1) = parent_river.pos(offset);
            if continent.get_edge_value(x1, z1) >= self.control_points.inland {
                let x2 = x1 - dx * length;
                let z2 = z1 - dz * length;
                if continent.get_edge_value(x2, z2) >= self.control_points.inland {
                    let config = if depth == 0 && !self.branch_size_from_main {
                        self.fork_config
                    } else {
                        parent_carver.create_fork_config(offset, self.levels)
                    };
                    let candidate = River::new(x2, z2, x1, z1);
                    let overlaps = roots
                        .iter()
                        .any(|r| r.overlaps_candidate(&candidate, parent_ptr));
                    if !overlaps {
                        let valley_w = VALLEY_WIDTH * next_variance(rng, FORK_VALLEY);
                        let valley_curve = self.get_valley_type(rng);
                        let fork_warp = parent_warp.create_child(0.15, 0.75, 0.65, rng);
                        let carver = RiverCarver::new(
                            candidate,
                            fork_warp,
                            config,
                            self.levels,
                            valley_w,
                            valley_curve,
                            self.valley_slope,
                            self.valley_follows_meanders,
                        );
                        let child = Network {
                            carver,
                            lakes: Vec::new(),
                            wetlands: Vec::new(),
                            children: Vec::new(),
                            bounds: Boundsf::EMPTY,
                        };
                        let parent_mut = get_node_mut(roots, root_idx, path);
                        let child_idx = parent_mut.children.len();
                        parent_mut.children.push(child);

                        let mut child_path = path.to_vec();
                        child_path.push(child_idx);
                        self.generate_forks(
                            continent,
                            roots,
                            root_idx,
                            &child_path,
                            FORK_SPACING,
                            rng,
                            depth + 1,
                        );
                    }
                }
            }
            offset += next_variance(rng, spacing);
        }

        let parent_mut = get_node_mut(roots, root_idx, path);
        self.add_lake(parent_mut, rng);
    }

    #[must_use]
    pub fn generate_rivers(
        &self,
        continent: &AdvancedContinent,
        cx: i32,
        cz: i32,
        id: i64,
    ) -> Rivermap {
        let mut rng = JavaRandom::new(id.wrapping_add(self.seed_base));
        let mut s = id as i32;
        s = s.wrapping_add(1);
        let lake_a = noises::domain_perlin(s, 200, 1, 300.0);
        s = s.wrapping_add(1);
        let lake_b = noises::domain_perlin(s, 50, 2, 50.0);
        let lake_warp = Domain::combine_add(lake_a, lake_b);

        s = s.wrapping_add(1);
        let river_a = noises::domain_perlin(s, 95, 1, 25.0);
        s = s.wrapping_add(1);
        let river_b = noises::domain_perlin(s, 16, 1, 5.0);
        let river_warp = Domain::combine_add(river_a, river_b);

        let mut roots = Vec::with_capacity(self.river_count as usize);
        if self.river_count > 0 {
            let start = rng.next_float();
            let spacing = PI2 / self.river_count as f32;
            let space_var = spacing * 0.75;
            let space_bias = -space_var * 0.5;
            for i in 0..self.river_count {
                let angle =
                    start + spacing * i as f32 + (rng.next_float() * space_var + space_bias);
                let dx = angle.sin();
                let dz = angle.cos();
                let start_mod = 0.05 + rng.next_float() * 0.45;
                let length = continent.distance_to_ocean(cx, cz, dx, dz);
                let start_dist = (start_mod * length).max(400.0);
                let x1 = (cx as f32 + dx * start_dist) as i32 as f32;
                let z1 = (cz as f32 + dz * start_dist) as i32 as f32;
                let x2 = (cx as f32 + dx * length) as i32 as f32;
                let z2 = (cz as f32 + dz * length) as i32 as f32;

                let river = River::new(x1, z1, x2, z2);
                let valley_w = VALLEY_WIDTH * next_variance(&mut rng, MAIN_VALLEY);
                let valley_curve = self.get_valley_type(&mut rng);
                let warp = RiverWarp::create(0.1, 0.85, &mut rng);
                let carver = RiverCarver::new(
                    river,
                    warp,
                    self.main_config,
                    self.levels,
                    valley_w,
                    valley_curve,
                    self.valley_slope,
                    self.valley_follows_meanders,
                );
                let mut net = Network {
                    carver,
                    lakes: Vec::new(),
                    wetlands: Vec::new(),
                    children: Vec::new(),
                    bounds: Boundsf::EMPTY,
                };
                self.add_lake(&mut net, &mut rng);
                roots.push(net);
            }
        }

        rng.shuffle(&mut roots);

        for root_idx in 0..roots.len() {
            self.generate_forks(
                continent,
                &mut roots,
                root_idx,
                &[],
                MAIN_SPACING,
                &mut rng,
                0,
            );
        }
        for root in &mut roots {
            self.generate_wetlands(root, &mut rng);
        }
        let networks = roots.into_iter().map(Network::finalize_root).collect();

        Rivermap {
            cx,
            cz,
            lake_warp,
            river_warp,
            networks,
        }
    }
}

fn get_node<'a>(roots: &'a [Network], root_idx: usize, path: &[usize]) -> &'a Network {
    let mut node = &roots[root_idx];
    for &idx in path {
        node = &node.children[idx];
    }
    node
}

fn get_node_mut<'a>(roots: &'a mut [Network], root_idx: usize, path: &[usize]) -> &'a mut Network {
    let mut node = &mut roots[root_idx];
    for &idx in path {
        node = &mut node.children[idx];
    }
    node
}
