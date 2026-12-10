use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Fast zero-dependency `FxHasher` for `Rivermap` & `Tile` caches.
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash =
                (self.hash.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.write_u64(i as u32 as u64);
    }
}

pub type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// Exact 48-bit LCG matching `java.util.Random`.
#[derive(Clone, Debug)]
pub struct JavaRandom {
    state: u64,
}

impl JavaRandom {
    const MULTIPLIER: u64 = 0x0005_DEEC_E66D;
    const ADDEND: u64 = 0xB;
    const MASK: u64 = (1 << 48) - 1;

    #[must_use]
    pub const fn new(seed: i64) -> Self {
        Self {
            state: ((seed as u64) ^ Self::MULTIPLIER) & Self::MASK,
        }
    }

    #[inline]
    const fn next(&mut self, bits: u32) -> i32 {
        self.state = self
            .state
            .wrapping_mul(Self::MULTIPLIER)
            .wrapping_add(Self::ADDEND)
            & Self::MASK;
        (self.state >> (48 - bits)) as i32
    }

    #[inline]
    pub const fn next_int(&mut self) -> i32 {
        self.next(32)
    }

    #[inline]
    pub fn next_int_bound(&mut self, bound: i32) -> i32 {
        if bound <= 1 {
            return 0;
        }
        if bound.isolate_lowest_one() == bound {
            return ((i64::from(bound) * i64::from(self.next(31))) >> 31) as i32;
        }
        loop {
            let bits = self.next(31);
            let val = bits % bound;
            if bits.wrapping_sub(val).wrapping_add(bound - 1) >= 0 {
                return val;
            }
        }
    }

    #[inline]
    pub fn next_float(&mut self) -> f32 {
        self.next(24) as f32 / (1u32 << 24) as f32
    }

    #[inline]
    pub const fn next_boolean(&mut self) -> bool {
        self.next(1) != 0
    }

    /// Exact port of `java.util.Collections.shuffle(list, rng)`.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (2..=slice.len()).rev() {
            let j = self.next_int_bound(i as i32) as usize;
            slice.swap(i - 1, j);
        }
    }
}

/// `ReTerraForged`'s sequential seed cursor (`Seed.java`).
/// `offset(k)` always branches relative to `root`, not the current cursor.
#[derive(Clone, Copy, Debug)]
pub struct Seed {
    root: i32,
    value: i32,
}

impl Seed {
    #[must_use]
    pub const fn new(root: i32) -> Self {
        Self { root, value: root }
    }

    #[must_use]
    pub const fn from_world_seed(world_seed: i64) -> Self {
        Self::new(world_seed as i32)
    }

    #[must_use]
    pub const fn root(&self) -> i32 {
        self.root
    }

    #[inline]
    pub const fn next(&mut self) -> i32 {
        let current = self.value;
        self.value = self.value.wrapping_add(1);
        current
    }

    #[must_use]
    pub const fn offset(&self, offset: i32) -> Self {
        Self::new(self.root.wrapping_add(offset))
    }
}

/// `ReTerraForged` vertical height scale (`Levels.java`).
///
/// Heights in `Cell` are normalized relative to `world_height` (e.g., `256` for vanilla RTF,
/// or `512` for our 1,024-tall Overworld). Heights > `1.0` are valid and map smoothly above
/// `world_height` up to the dimension ceiling.
#[derive(Clone, Copy, Debug)]
pub struct Levels {
    pub world_height: i32,
    pub unit: f32,
    pub water_level: i32,
    pub ground_level: i32,
    pub water_y: i32,
    pub ground_y: i32,
    pub water: f32,
    pub ground: f32,
}

impl Levels {
    #[must_use]
    pub fn new(height: i32, sea_level: i32) -> Self {
        let world_height = height.max(1);
        let unit = 1.0 / world_height as f32;
        let water_level = sea_level;
        let ground_level = sea_level + 1;
        let water_y = (water_level - 1).min(world_height);
        let ground_y = (ground_level - 1).min(world_height);
        let water = water_y as f32 / world_height as f32;
        let ground = ground_y as f32 / world_height as f32;
        Self {
            world_height,
            unit,
            water_level,
            ground_level,
            water_y,
            ground_y,
            water,
            ground,
        }
    }

    #[inline]
    #[must_use]
    pub fn scale_i32(&self, f: f32) -> i32 {
        (f * self.world_height as f32) as i32
    }

    #[inline]
    #[must_use]
    pub fn scale_f32(&self, level: i32) -> f32 {
        level as f32 / self.world_height as f32
    }

    #[inline]
    #[must_use]
    pub fn water(&self, delta: i32) -> f32 {
        (self.water_y + delta) as f32 / self.world_height as f32
    }

    #[inline]
    #[must_use]
    pub fn ground(&self, delta: i32) -> f32 {
        (self.ground_y + delta) as f32 / self.world_height as f32
    }

    #[inline]
    #[must_use]
    pub fn elevation(&self, height: f32) -> f32 {
        if height <= self.water {
            0.0
        } else {
            (height - self.water) / (1.0 - self.water).max(1e-6)
        }
    }
}

/// Coastal & ocean threshold control points (`WorldSettings.ControlPoints`).
#[derive(Clone, Copy, Debug)]
pub struct ControlPoints {
    pub island_inland: f32,
    pub island_coast: f32,
    pub deep_ocean: f32,
    pub shallow_ocean: f32,
    pub beach: f32,
    pub coast: f32,
    pub inland: f32,
}

impl Default for ControlPoints {
    fn default() -> Self {
        Self {
            island_inland: 0.6,
            island_coast: 0.3,
            deep_ocean: 0.1,
            shallow_ocean: 0.25,
            beach: 0.327,
            coast: 0.448,
            inland: 0.502,
        }
    }
}

impl ControlPoints {
    #[inline]
    #[must_use]
    pub fn coast_marker(&self) -> f32 {
        self.coast + (self.inland - self.coast) * 0.5
    }
}

/// `ReTerraForged` terrain landform categories (`TerrainType.java`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TerrainType {
    DeepOcean,
    ShallowOcean,
    Coast,
    Beach,
    River,
    Lake,
    Wetland,
    #[default]
    Flats,
    Steppe,
    Plains,
    Hills1,
    Hills2,
    Dales,
    Plateau,
    Badlands,
    Torridonian,
    Mountains1,
    Mountains2,
    Mountains3,
    MountainChain,
    Volcano,
    VolcanoPipe,
}

impl TerrainType {
    #[inline]
    #[must_use]
    pub const fn overrides_river(self) -> bool {
        matches!(
            self,
            Self::DeepOcean
                | Self::ShallowOcean
                | Self::Coast
                | Self::Beach
                | Self::Wetland
                | Self::Mountains1
                | Self::Mountains2
                | Self::Mountains3
                | Self::MountainChain
                | Self::Volcano
                | Self::VolcanoPipe
        )
    }

    #[inline]
    #[must_use]
    pub const fn is_ocean(self) -> bool {
        matches!(self, Self::DeepOcean | Self::ShallowOcean)
    }

    #[inline]
    #[must_use]
    pub const fn is_shallow_ocean(self) -> bool {
        matches!(self, Self::ShallowOcean)
    }

    #[inline]
    #[must_use]
    pub const fn is_deep_ocean(self) -> bool {
        matches!(self, Self::DeepOcean)
    }

    #[inline]
    #[must_use]
    pub const fn is_coast(self) -> bool {
        matches!(self, Self::Coast | Self::Beach)
    }

    #[inline]
    #[must_use]
    pub const fn is_river(self) -> bool {
        matches!(self, Self::River)
    }

    #[inline]
    #[must_use]
    pub const fn is_lake(self) -> bool {
        matches!(self, Self::Lake)
    }

    #[inline]
    #[must_use]
    pub const fn is_wetland(self) -> bool {
        matches!(self, Self::Wetland)
    }

    #[inline]
    #[must_use]
    pub const fn is_mountain(self) -> bool {
        matches!(
            self,
            Self::Mountains1
                | Self::Mountains2
                | Self::Mountains3
                | Self::MountainChain
                | Self::Volcano
                | Self::VolcanoPipe
        )
    }

    #[inline]
    #[must_use]
    pub const fn is_flat(self) -> bool {
        matches!(
            self,
            Self::Flats | Self::Steppe | Self::Plains | Self::Coast | Self::Beach
        )
    }

    #[inline]
    #[must_use]
    pub const fn is_submerged(self) -> bool {
        matches!(
            self,
            Self::DeepOcean | Self::ShallowOcean | Self::River | Self::Lake
        )
    }

    #[inline]
    #[must_use]
    pub const fn erosion_modifier(self) -> f32 {
        match self {
            Self::Badlands | Self::Plateau => 0.35,
            Self::Volcano | Self::VolcanoPipe => 0.45,
            Self::Torridonian => 0.65,
            Self::Mountains1 | Self::Mountains2 | Self::Mountains3 | Self::MountainChain => 1.0,
            Self::Hills1 | Self::Hills2 | Self::Dales => 0.9,
            Self::Flats | Self::Steppe | Self::Plains | Self::Coast | Self::Beach => 0.75,
            Self::DeepOcean | Self::ShallowOcean | Self::River | Self::Lake | Self::Wetland => 0.0,
        }
    }
}

/// `ReTerraForged` 10-class Whittaker climate biome (`BiomeType.java`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum BiomeType {
    TropicalRainforest,
    Savanna,
    Desert,
    #[default]
    TemperateRainforest,
    TemperateForest,
    Grassland,
    ColdSteppe,
    Steppe,
    Taiga,
    Tundra,
    Alpine,
}

impl BiomeType {
    #[inline]
    #[must_use]
    pub const fn is_wet_for_swamp(self) -> bool {
        matches!(
            self,
            Self::TropicalRainforest
                | Self::TemperateRainforest
                | Self::TemperateForest
                | Self::Taiga
        )
    }

    #[inline]
    #[must_use]
    pub const fn is_extreme(self) -> bool {
        matches!(self, Self::Desert | Self::Tundra | Self::Alpine)
    }
}

/// Per-column terrain + climate + erosion cell (`Cell.java`).
#[derive(Clone, Copy, Debug)]
pub struct Cell {
    pub height: f32,
    pub height_eroded: f32,
    pub continent_id: f32,
    pub continent_edge: f32,
    pub continent_distance: f32,
    pub continent_x: i32,
    pub continent_z: i32,
    pub terrain_region_id: f32,
    pub terrain_region_edge: f32,
    pub terrain_region_center_x: f32,
    pub terrain_region_center_z: f32,
    pub biome_region_id: f32,
    pub biome_region_edge: f32,
    pub macro_biome_id: f32,
    pub temperature: f32,
    pub moisture: f32,
    pub gradient: f32,
    pub erosion: f32,
    pub weirdness: f32,
    pub sediment: f32,
    pub river_mask: f32,
    pub beach_noise: f32,
    pub terrain: TerrainType,
    pub biome_type: BiomeType,
    pub erosion_mask: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self::new()
    }
}

impl Cell {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            height: 0.0,
            height_eroded: 0.0,
            continent_id: 0.0,
            continent_edge: 0.0,
            continent_distance: 0.0,
            continent_x: 0,
            continent_z: 0,
            terrain_region_id: 0.0,
            terrain_region_edge: 0.0,
            terrain_region_center_x: 0.0,
            terrain_region_center_z: 0.0,
            biome_region_id: 0.0,
            biome_region_edge: 0.0,
            macro_biome_id: 0.0,
            temperature: 0.5,
            moisture: 0.5,
            gradient: 0.0,
            erosion: 0.0,
            weirdness: 0.0,
            sediment: 0.0,
            river_mask: 1.0,
            beach_noise: 0.0,
            terrain: TerrainType::Flats,
            biome_type: BiomeType::TemperateForest,
            erosion_mask: false,
        }
    }

    #[inline]
    pub const fn reset(&mut self) {
        *self = Self::new();
    }
}

/// `ReTerraForged`'s packed `(x, z)` key (`PosUtil.pack`).
#[inline]
#[must_use]
pub const fn pack_pos(x: i32, z: i32) -> i64 {
    (((x as u32) as u64) << 32 | ((z as u32) as u64)) as i64
}
