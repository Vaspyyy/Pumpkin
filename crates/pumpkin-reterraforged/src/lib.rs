//! Pure-Rust `ReTerraForged` 0.0.36 Overworld terrain, river network, climate, hydraulic erosion,
//! and geological strata engine shared identically by `PunyPumpkin` (server) and Horizon Client
//! (256-512+ chunk Vulkan far-LODs).

pub mod cell;
pub mod climate;
pub mod continent;
pub mod noise;
pub mod preset;
pub mod rivermap;
pub mod strata;
pub mod tables;
pub mod terrain;
pub mod tile;

use std::sync::Arc;

use cell::{BiomeType, Cell, Levels, Seed, TerrainType};
use climate::ClimateEngine;
use continent::AdvancedContinent;
use preset::Preset;
use strata::{RockKind, StrataEngine, SurfaceKind};
use terrain::{TerrainGraph, modify_volcano_type};
use tile::{Tile, TileCache, WorldFilters, block_to_tile, build_tile};

/// Clean game-independent column sample returned to both `PunyPumpkin` and Horizon Client.
#[derive(Clone, Copy, Debug)]
pub struct RtfColumn {
    /// Final block surface Y (clamped to `[min_y + 1, max_y]`).
    pub surface_y: i32,
    /// Sea level Y (default `63`, water fills up to `water_y = 62`).
    pub sea_level: i32,
    /// Normalized terrain height (`cell.height`, `0.0..~1.3`).
    pub height_norm: f32,
    /// Post-erosion slope/steepness (`0.0..1.0`).
    pub gradient: f32,
    /// Hydraulic sediment deposit amount.
    pub sediment: f32,
    /// River valley mask (`0.0` in river bed, `1.0` outside valley).
    pub river_mask: f32,
    /// Continent edge value (`0.0` deep ocean, `>= 0.502` inland).
    pub continent_edge: f32,
    /// Climate temperature (`0.0..1.0`, altitude-cooled).
    pub temperature: f32,
    /// Climate moisture (`0.0..1.0`, continentality-modulated).
    pub moisture: f32,
    /// Vanilla-compatible erosion parameter.
    pub erosion: f32,
    /// Vanilla-compatible weirdness parameter.
    pub weirdness: f32,
    /// `ReTerraForged` terrain landform class.
    pub terrain: TerrainType,
    /// `ReTerraForged` Whittaker climate biome class.
    pub biome: BiomeType,
    /// Resolved top surface material (grass, rock cliff, scree, sand, snow, terracotta, volcano).
    pub surface: SurfaceKind,
    /// Whether natural snow covers the surface.
    pub has_snow: bool,
    /// Snow layer thickness (`0` = full block or none, `1..=7` = fractional snow layers).
    pub snow_layers: u8,
}

/// Thread-safe (`Send + Sync`) `ReTerraForged` 0.0.36 world generator.
pub struct RtfWorld {
    pub seed: i64,
    pub preset: Preset,
    pub levels: Levels,
    pub min_y: i32,
    pub max_y: i32,
    continent: AdvancedContinent,
    terrain: TerrainGraph,
    climate: ClimateEngine,
    filters: WorldFilters,
    tile_cache: TileCache,
    strata: StrataEngine,
}

impl RtfWorld {
    /// Creates a `ReTerraForged` world with the given seed, preset, and dimension vertical bounds.
    #[must_use]
    pub fn new(seed: i64, preset: Preset, min_y: i32, max_y: i32) -> Self {
        let levels = preset.properties.levels();
        let mut s = Seed::from_world_seed(seed);

        let continent = AdvancedContinent::new(
            &mut s,
            &preset.continent,
            preset.control_points,
            &preset.rivers,
            levels,
        );
        let terrain = TerrainGraph::new(
            &mut s,
            &preset.terrain,
            &preset.properties,
            preset.control_points,
        );
        let climate = ClimateEngine::new(&mut s, &preset.climate, preset.control_points, levels);
        let filters = WorldFilters::new(
            s.root(),
            preset.erosion,
            preset.smoothing,
            preset.control_points,
            levels,
        );
        let strata = StrataEngine::new(seed, preset.surface, levels);

        Self {
            seed,
            preset,
            levels,
            min_y,
            max_y,
            continent,
            terrain,
            climate,
            filters,
            tile_cache: TileCache::new(),
            strata,
        }
    }

    /// Creates `PunyPumpkin` + Horizon's shared 1,024-tall Overworld `ReTerraForged` generator.
    #[must_use]
    pub fn new_titanic_1024(seed: i64) -> Self {
        Self::new(seed, Preset::titanic_1024(), -64, 959)
    }

    /// Evaluates raw pre-filter ground + rivers + climate into `cell` at world `(x, z)`.
    pub fn eval_raw_cell(&self, x: f32, z: f32, cell: &mut Cell) {
        cell.reset();
        self.continent.apply(cell, x, z);
        self.terrain.apply(cell, x, z);
        let rivermap = self
            .continent
            .get_rivermap(cell.continent_x, cell.continent_z);
        rivermap.apply(cell, x, z);
        modify_volcano_type(cell, self.levels);
        self.climate.apply(&self.continent, cell, x, z);
        self.terrain.apply_river_climate_hooks(cell);
    }

    /// Retrieves or builds the hydraulically eroded & smoothed 128x128 tile containing `(block_x, block_z)`.
    #[must_use]
    pub fn get_tile(&self, tile_x: i32, tile_z: i32) -> Arc<Tile> {
        self.tile_cache.get_or_build(tile_x, tile_z, |tx, tz| {
            build_tile(tx, tz, &self.filters, |wx, wz, cell| {
                self.eval_raw_cell(wx, wz, cell);
            })
        })
    }

    #[inline]
    fn cell_to_column(&self, cell: &Cell, x: i32, z: i32) -> RtfColumn {
        let raw_y = self.levels.scale_i32(cell.height);
        let surface_y = raw_y.clamp(self.min_y + 4, self.max_y - 4);
        let (surface, has_snow, snow_layers) = self.strata.resolve_surface(cell, x, z, surface_y);
        RtfColumn {
            surface_y,
            sea_level: self.levels.water_level,
            height_norm: cell.height,
            gradient: cell.gradient,
            sediment: cell.sediment,
            river_mask: cell.river_mask,
            continent_edge: cell.continent_edge,
            temperature: cell.temperature,
            moisture: cell.moisture,
            erosion: cell.erosion,
            weirdness: cell.weirdness,
            terrain: cell.terrain,
            biome: cell.biome_type,
            surface,
            has_snow,
            snow_layers,
        }
    }

    /// Samples the full post-erosion, post-smoothing `ReTerraForged` column at `(x, z)` from an
    /// already-fetched `Tile` (zero cache lookup overhead).
    #[inline]
    #[must_use]
    pub fn column_from_tile(&self, tile: &Tile, x: i32, z: i32) -> RtfColumn {
        self.cell_to_column(tile.lookup(x, z), x, z)
    }

    /// Samples the full post-erosion, post-smoothing `ReTerraForged` column at `(x, z)`.
    /// Identical bit-for-bit on both `PunyPumpkin` server and Horizon Client!
    #[must_use]
    pub fn sample_column(&self, x: i32, z: i32) -> RtfColumn {
        let tile = self.get_tile(block_to_tile(x), block_to_tile(z));
        let cell = tile.lookup(x, z);
        self.cell_to_column(cell, x, z)
    }

    /// Fast un-tiled column sample for ultra-far Horizon LOD strides (`stride >= 32` blocks)
    /// where individual hydraulic droplets are sub-pixel. Computes finite-difference gradient
    /// so cliff rock exposure and snowline still match close-up eroded tiles seamlessly!
    #[must_use]
    pub fn sample_column_fast_lod(&self, x: i32, z: i32) -> RtfColumn {
        let mut cell = Cell::new();
        self.eval_raw_cell(x as f32, z as f32, &mut cell);

        // Estimate steepness for cliff/snow coloring on far LODs
        let mut nx = Cell::new();
        self.eval_raw_cell((x + 4) as f32, z as f32, &mut nx);
        let mut nz = Cell::new();
        self.eval_raw_cell(x as f32, (z + 4) as f32, &mut nz);
        let dx = (cell.height - nx.height.max(self.levels.water)).abs();
        let dz = (cell.height - nz.height.max(self.levels.water)).abs();
        cell.gradient = ((dx + dz) * 18.0).min(1.0);

        if cell.terrain.is_coast()
            && !cell.terrain.is_wetland()
            && cell.continent_edge < self.preset.control_points.beach
        {
            cell.terrain = TerrainType::Beach;
        }
        self.cell_to_column(&cell, x, z)
    }

    /// Fills all 256 columns (`z * 16 + x`) of chunk `(chunk_x, chunk_z)` with a SINGLE tile lookup!
    pub fn fill_chunk_columns(&self, chunk_x: i32, chunk_z: i32, out: &mut [RtfColumn; 256]) {
        let base_x = chunk_x << 4;
        let base_z = chunk_z << 4;
        let tile = self.get_tile(block_to_tile(base_x), block_to_tile(base_z));
        for lz in 0..16usize {
            let wz = base_z + lz as i32;
            let row = lz << 4;
            for lx in 0..16usize {
                let wx = base_x + lx as i32;
                let cell = tile.lookup(wx, wz);
                out[row + lx] = self.cell_to_column(cell, wx, wz);
            }
        }
    }

    /// Samples geological strata rock at `(x, y, z)`.
    #[inline]
    #[must_use]
    pub fn rock_at(
        &self,
        x: i32,
        y: i32,
        z: i32,
        surface_y: i32,
        terrain: TerrainType,
    ) -> RockKind {
        self.strata.rock_at(x, y, z, surface_y, terrain)
    }

    /// Evaluates fast dry 3D cave density (`< 0.0` carves air).
    #[inline]
    #[must_use]
    pub fn cave_density(&self, x: i32, y: i32, z: i32, surface_y: i32) -> f32 {
        self.strata.cave_density(x, y, z, surface_y)
    }

    /// Finds a scenic, safe inland spawn position `(x, surface_y + 1, z)` near `(0, 0)` on the
    /// origin continent (gentle slope, above sea level, not submerged/volcano pipe).
    #[must_use]
    pub fn find_spawn_position(&self) -> (i32, i32, i32) {
        // First locate the origin continent's center or scan outward in expanding rings
        let mut best: Option<(f32, i32, i32, i32)> = None;
        let step = 48;
        for ring in 0..=40i32 {
            let r = ring * step;
            let samples = if ring == 0 { 1 } else { 16 };
            for i in 0..samples {
                let angle = (i as f32 / samples as f32) * std::f32::consts::TAU;
                let x = (r as f32 * angle.cos()) as i32;
                let z = (r as f32 * angle.sin()) as i32;
                let col = self.sample_column_fast_lod(x, z);
                if col.surface_y >= self.levels.water_level + 4
                    && col.surface_y <= self.levels.water_level + 120
                    && col.continent_edge >= self.preset.control_points.inland
                    && !col.terrain.is_submerged()
                    && col.terrain != TerrainType::VolcanoPipe
                    && col.gradient < 0.35
                {
                    let exact = self.sample_column(x, z);
                    if exact.surface_y >= self.levels.water_level + 2
                        && !exact.terrain.is_submerged()
                        && exact.gradient < 0.4
                    {
                        let dist_pen = ((x * x + z * z) as f32).sqrt() * 0.0005;
                        let score = exact.gradient * 2.0 + dist_pen;
                        if best.is_none_or(|(bs, _, _, _)| score < bs) {
                            best = Some((score, x, exact.surface_y + 1, z));
                        }
                        if ring <= 6 && exact.gradient < 0.2 {
                            return (x, exact.surface_y + 1, z);
                        }
                    }
                }
            }
            if let Some((_, bx, by, bz)) = best
                && ring >= 12
            {
                return (bx, by, bz);
            }
        }
        if let Some((_, bx, by, bz)) = best {
            return (bx, by, bz);
        }
        let fallback = self.sample_column(0, 0);
        (0, fallback.surface_y.max(self.levels.water_level) + 1, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtf_titanic_world_generates_diverse_terrain_and_rivers() {
        let world = RtfWorld::new_titanic_1024(42);
        let (sx, sy, sz) = world.find_spawn_position();
        assert!(
            sy > world.levels.water_level && sy <= world.max_y,
            "spawn y={sy} out of valid range at ({sx}, {sz})"
        );
        let spawn_col = world.sample_column(sx, sz);
        assert_eq!(spawn_col.surface_y + 1, sy);

        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        let mut saw_ocean = false;
        let mut saw_river = false;
        let mut saw_mountain = false;
        let mut biomes = std::collections::HashSet::new();

        for gz in -10..=10 {
            for gx in -10..=10 {
                let col = world.sample_column_fast_lod(gx * 400, gz * 400);
                min_y = min_y.min(col.surface_y);
                max_y = max_y.max(col.surface_y);
                if col.terrain.is_ocean() {
                    saw_ocean = true;
                }
                if col.river_mask < 0.7 || col.terrain.is_river() || col.terrain.is_lake() {
                    saw_river = true;
                }
                if col.terrain.is_mountain() || col.surface_y > 260 {
                    saw_mountain = true;
                }
                biomes.insert(col.biome);
            }
        }
        assert!(min_y < 60, "expected ocean depths, min_y={min_y}");
        assert!(max_y > 250, "expected titanic mountains, max_y={max_y}");
        assert!(saw_ocean, "expected oceans in 8km survey");
        assert!(saw_river, "expected rivers/valleys in 8km survey");
        assert!(saw_mountain, "expected mountains in 8km survey");
        assert!(
            biomes.len() >= 4,
            "expected diverse Whittaker biomes, got {}",
            biomes.len()
        );
    }

    #[test]
    fn tile_and_chunk_fill_match_exact() {
        let world = RtfWorld::new_titanic_1024(1337);
        let mut cols = [world.sample_column(0, 0); 256];
        world.fill_chunk_columns(3, -5, &mut cols);
        for lz in 0..16 {
            for lx in 0..16 {
                let single = world.sample_column((3 << 4) + lx as i32, (-5 << 4) + lz as i32);
                let chunked = cols[(lz << 4) + lx];
                assert_eq!(single.surface_y, chunked.surface_y);
                assert_eq!(single.surface, chunked.surface);
                assert_eq!(single.biome, chunked.biome);
                assert_eq!(single.terrain, chunked.terrain);
            }
        }
    }

    /// Generates shaded relief PPMs (easily converted to PNG) for visual inspection:
    ///   `cargo test -p pumpkin-reterraforged --release dump_relief_maps -- --ignored --nocapture`
    #[test]
    #[ignore = "visual relief map dump"]
    fn dump_relief_maps() {
        let world = RtfWorld::new_titanic_1024(42);
        let out_dir = std::env::var("RTF_MAP_OUT").unwrap_or_else(|_| "/tmp".to_string());

        // 1. High-detail 512x512 local map (2048x2048 blocks = 4 blocks/px, WITH full hydraulic erosion!)
        render_ppm(
            &world,
            &format!("{out_dir}/rtf_eroded_2km.ppm"),
            512,
            4,
            true,
        );
        // 2. Macro 768x768 continental map (16,896x16,896 blocks = 22 blocks/px)
        render_ppm(
            &world,
            &format!("{out_dir}/rtf_continent_16km.ppm"),
            768,
            22,
            false,
        );
    }

    fn render_ppm(world: &RtfWorld, path: &str, size: usize, step: i32, eroded: bool) {
        let half = (size as i32) / 2;
        let mut heights = vec![0i32; size * size];
        let mut cols = Vec::with_capacity(size * size);
        for py in 0..size {
            let wz = (py as i32 - half) * step;
            for px in 0..size {
                let wx = (px as i32 - half) * step;
                let c = if eroded {
                    world.sample_column(wx, wz)
                } else {
                    world.sample_column_fast_lod(wx, wz)
                };
                heights[py * size + px] = c.surface_y;
                cols.push(c);
            }
        }

        let mut buf = Vec::with_capacity(size * size * 3 + 64);
        buf.extend_from_slice(format!("P6\n{size} {size}\n255\n").as_bytes());
        let sea = world.levels.water_level;
        for py in 0..size {
            for px in 0..size {
                let idx = py * size + px;
                let c = cols[idx];
                let h = heights[idx];
                let hx = heights[py * size + (px + 1).min(size - 1)] - h;
                let hz = heights[(py + 1).min(size - 1) * size + px] - h;
                let shade = (1.0 - (hx as f32 * 0.7 + hz as f32 * 0.7) / (step as f32 * 2.5))
                    .clamp(0.45, 1.35);

                let (r, g, b): (f32, f32, f32) = if h < sea {
                    let depth = ((sea - h) as f32 / 60.0).clamp(0.0, 1.0);
                    if c.terrain.is_river() || c.terrain.is_lake() {
                        (48.0, 128.0, 215.0)
                    } else {
                        (
                            36.0 * (1.0 - depth * 0.65),
                            96.0 * (1.0 - depth * 0.65),
                            172.0 * (1.0 - depth * 0.45),
                        )
                    }
                } else if c.has_snow || matches!(c.surface, SurfaceKind::SnowBlock) {
                    (238.0, 244.0, 250.0)
                } else if matches!(c.surface, SurfaceKind::BadlandsTerracotta) {
                    (192.0, 108.0, 68.0)
                } else if matches!(c.surface, SurfaceKind::Sand | SurfaceKind::SmoothSandstone) {
                    (222.0, 206.0, 148.0)
                } else if matches!(c.surface, SurfaceKind::VolcanoMagma) {
                    (240.0, 90.0, 20.0)
                } else if matches!(c.surface, SurfaceKind::VolcanoBlackstone) {
                    (46.0, 42.0, 50.0)
                } else if matches!(c.surface, SurfaceKind::Rock(_)) {
                    (128.0, 126.0, 122.0)
                } else if matches!(c.surface, SurfaceKind::Gravel | SurfaceKind::CoarseDirt) {
                    (138.0, 122.0, 96.0)
                } else {
                    match c.biome {
                        BiomeType::TropicalRainforest => (42.0, 124.0, 52.0),
                        BiomeType::TemperateRainforest => (54.0, 134.0, 74.0),
                        BiomeType::TemperateForest => (76.0, 146.0, 68.0),
                        BiomeType::Grassland => (116.0, 166.0, 76.0),
                        BiomeType::Savanna | BiomeType::Steppe => (166.0, 162.0, 82.0),
                        BiomeType::Taiga => (68.0, 114.0, 82.0),
                        BiomeType::ColdSteppe => (124.0, 136.0, 106.0),
                        BiomeType::Desert => (222.0, 204.0, 140.0),
                        BiomeType::Tundra | BiomeType::Alpine => (210.0, 220.0, 224.0),
                    }
                };
                let s = if h < sea { 1.0 } else { shade };
                buf.push((r * s).clamp(0.0, 255.0) as u8);
                buf.push((g * s).clamp(0.0, 255.0) as u8);
                buf.push((b * s).clamp(0.0, 255.0) as u8);
            }
        }
        let _ = std::fs::write(path, buf);
    }
}
