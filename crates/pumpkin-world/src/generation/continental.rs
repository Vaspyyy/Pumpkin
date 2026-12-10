//! Epic gigantic-scale ReTerraForged-inspired continental Overworld generator.
//!
//! Pure deterministic 2D heightmap + meandering navigable river networks + macro geological
//! landform blending + altitude-cooled climate + slope-aware strata + fast 3D underground
//! dry interconnected caverns. Designed both for ultra-fast `PunyPumpkin` chunk generation
//! and as a pure `(seed, x, z)` sampler reusable directly by Horizon's far-LOD system.

use pumpkin_data::{Block, BlockStateId, chunk::Biome};

/// Standard Overworld sea level.
pub const SEA_LEVEL: i32 = 63;
/// Deep underground lava lake level.
pub const DEEP_LAVA_LEVEL: i32 = -54;

/// Per-column terrain sample produced by [`ContinentalTerrain::sample_column`].
#[derive(Clone, Copy, Debug)]
pub struct ColumnSample {
    /// Final solid surface Y coordinate (inclusive top solid block).
    pub surface_y: i32,
    /// Sea-floor / solid height (same as `surface_y`, always below `SEA_LEVEL` in water).
    pub is_ocean: bool,
    /// True inside a navigable river channel (`surface_y < SEA_LEVEL` inland).
    pub is_river: bool,
    /// 0.0..=1.0 intensity of being on a sandy/alluvial riverbank or coastal beach.
    pub bank_factor: f32,
    /// 0.0..=1.0 intensity of badlands/terracotta massif geology.
    pub badlands_weight: f32,
    /// 0.0..=1.0 intensity of sweeping desert dune geology.
    pub desert_weight: f32,
    /// Altitude-cooled effective temperature in roughly `[-1.2, 1.0]`.
    pub effective_temp: f32,
    /// Macro moisture in roughly `[-1.0, 1.0]`.
    pub moisture: f32,
    /// Chosen vanilla biome ID matching climate, altitude, coast, and river.
    pub biome_id: u8,
}

/// Self-contained, `Send + Sync` continental world terrain generator seeded from `world_seed`.
#[derive(Clone, Debug)]
pub struct ContinentalTerrain {
    seed: u64,
    continent_seed: u64,
    warp_x_seed: u64,
    warp_z_seed: u64,
    river_a_seed: u64,
    river_b_seed: u64,
    river_warp_x_seed: u64,
    river_warp_z_seed: u64,
    temp_seed: u64,
    moisture_seed: u64,
    hills_seed: u64,
    mountain_chain_seed: u64,
    mountain_ridge_seed: u64,
    badlands_seed: u64,
    dune_seed: u64,
    detail_seed: u64,
    cave_cheese_seed: u64,
    cave_spag_a_seed: u64,
    cave_spag_b_seed: u64,
}

impl ContinentalTerrain {
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        const fn mix(mut x: u64) -> u64 {
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        }
        let s1 = mix(seed);
        let s2 = mix(s1);
        let s3 = mix(s2);
        let s4 = mix(s3);
        let s5 = mix(s4);
        let s6 = mix(s5);
        let s7 = mix(s6);
        let s8 = mix(s7);
        let s9 = mix(s8);
        let s10 = mix(s9);
        let s11 = mix(s10);
        let s12 = mix(s11);
        let s13 = mix(s12);
        let s14 = mix(s13);
        let s15 = mix(s14);
        let s16 = mix(s15);
        let s17 = mix(s16);
        let s18 = mix(s17);
        Self {
            seed,
            continent_seed: s1,
            warp_x_seed: s2,
            warp_z_seed: s3,
            river_a_seed: s4,
            river_b_seed: s5,
            river_warp_x_seed: s6,
            river_warp_z_seed: s7,
            temp_seed: s8,
            moisture_seed: s9,
            hills_seed: s10,
            mountain_chain_seed: s11,
            mountain_ridge_seed: s12,
            badlands_seed: s13,
            dune_seed: s14,
            detail_seed: s15,
            cave_cheese_seed: s16,
            cave_spag_a_seed: s17,
            cave_spag_b_seed: s18,
        }
    }

    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// Samples full column geology, elevation, river state, and biome at world block `(x, z)`.
    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn sample_column(&self, x: i32, z: i32) -> ColumnSample {
        let fx = f64::from(x);
        let fz = f64::from(z);

        // 1. Macro domain warp (gives organic continental coastlines and curved ridges).
        let wx = fbm2(fx / 1600.0, fz / 1600.0, self.warp_x_seed, 2) * 420.0;
        let wz = fbm2(fx / 1600.0, fz / 1600.0, self.warp_z_seed, 2) * 420.0;
        let px = fx + wx;
        let pz = fz + wz;

        // 2. Epic continental landmass (~3,400-block continents + real open oceans).
        let cont_macro = fbm2(px / 3400.0, pz / 3400.0, self.continent_seed, 4);
        let cont_coast = fbm2(fx / 650.0, fz / 650.0, self.detail_seed ^ 0x51A7, 2) * 0.10;
        // Soft coastal-continent lift around origin so players always spawn on a scenic continent.
        let origin_dist = fx.hypot(fz);
        let spawn_lift = 0.28 * smoothstep(1800.0, 450.0, origin_dist);
        let continent = cont_macro + cont_coast + spawn_lift;

        // 3. Macro climate fields (~2,800-block temperature & ~2,400-block moisture provinces).
        // Slight contrast boost counteracts fBm central-limit narrowing so hot deserts,
        // terracotta badlands, jungles, and polar tundras all form rich macro provinces.
        let temp_base = (fbm2(px / 2800.0, pz / 2800.0, self.temp_seed, 3) * 1.28).clamp(-1.0, 1.0);
        let moisture =
            (fbm2(px / 2400.0, pz / 2400.0, self.moisture_seed, 3) * 1.28).clamp(-1.0, 1.0);

        // 4. Ocean vs land elevation shaping.
        let is_ocean = continent < 0.0;
        let land_mask = smoothstep(-0.02, 0.16, continent);

        // Smooth continental shelf & deep ocean basin.
        let ocean_h = if continent < -0.25 {
            let deep = smoothstep(-0.25, -0.70, continent);
            let abyss_detail = fbm2(fx / 240.0, fz / 240.0, self.detail_seed, 2) * 5.0;
            lerp(44.0, 26.0, deep) + abyss_detail
        } else {
            let shelf = smoothstep(-0.25, 0.0, continent);
            lerp(44.0, 62.2, shelf)
        };

        // 5. Macro geological landforms on land.
        // 5a. Broad fertile plains & gentle rolling valleys (buildable heartlands).
        let plains_undulation =
            (fbm2(fx / 460.0, fz / 460.0, self.detail_seed, 3) * 0.5 + 0.5) * 14.0;
        let base_land = f64::from(SEA_LEVEL) + 2.5 + continent.max(0.0) * 18.0 + plains_undulation;

        // 5b. Sweeping wind-rippled desert dunes (hot + dry).
        let desert_w = smoothstep(0.12, 0.36, temp_base) * smoothstep(0.08, -0.22, moisture);
        let dune_swell = (fbm2(px / 420.0, pz / 420.0, self.dune_seed, 3) * 0.5 + 0.5) * 26.0;
        let dune_phase = (fx * 0.72 + fz * 0.69) / 30.0
            + fbm2(fx / 180.0, fz / 180.0, self.dune_seed ^ 0xBEEF, 2) * 2.8;
        let dune_ripple = (dune_phase.sin() * 0.5 + 0.5).powf(1.4) * 4.5;
        let dune_add = desert_w * (dune_swell + dune_ripple);

        // 5c. Dramatic stepped terracotta badlands massifs rising out of dry valleys.
        let badlands_noise = fbm2(px / 1150.0, pz / 1150.0, self.badlands_seed, 3);
        let badlands_w = desert_w * smoothstep(-0.04, 0.24, badlands_noise);
        let badlands_raw_ridge = ridged_fbm2(px / 520.0, pz / 520.0, self.badlands_seed ^ 0x77, 4);
        let badlands_raw_h = badlands_raw_ridge * 102.0 + 18.0;
        // Quantized geological plateau terracing (distinct stepped mesa ledges).
        let badlands_terraced = terrace(badlands_raw_h, 11.0, 0.62);
        let badlands_add = badlands_w * badlands_terraced;

        // 5d. Rolling wooded highlands & foothills (temperate/cool/humid interiors).
        let hills_mask = smoothstep(
            -0.08,
            0.45,
            fbm2(px / 1350.0, pz / 1350.0, self.hills_seed, 3),
        );
        let hills_shape =
            (fbm2(px / 520.0, pz / 520.0, self.hills_seed ^ 0x33, 4) * 0.5 + 0.5).powf(1.25) * 58.0;
        let hills_add = (1.0 - desert_w * 0.85) * hills_mask * hills_shape;

        // 5e. Epic gigantic eroded alpine mountain chains (up to Y ~265-275).
        let inland = smoothstep(0.14, 0.46, continent);
        let chain_raw = ridged_fbm2(px / 2400.0, pz / 2400.0, self.mountain_chain_seed, 3);
        let chain_mask = smoothstep(0.32, 0.72, chain_raw) * inland * (1.0 - badlands_w * 0.7);
        let peak_detail = eroded_ridged_fbm2(px / 680.0, pz / 680.0, self.mountain_ridge_seed, 5);
        // Concave talus foot transitioning into dramatic razor peaks.
        let mountain_add = chain_mask * (peak_detail.powf(1.35) * 198.0 + 14.0);

        let raw_land_h = base_land + dune_add + badlands_add + hills_add + mountain_add;
        let mut height = lerp(ocean_h, raw_land_h, land_mask);

        // 6. Coherent navigable meandering river networks carving continuous valleys to sea.
        let rwx = fbm2(fx / 720.0, fz / 720.0, self.river_warp_x_seed, 3) * 340.0;
        let rwz = fbm2(fx / 720.0, fz / 720.0, self.river_warp_z_seed, 3) * 340.0;
        let rx = fx + rwx;
        let rz = fz + rwz;

        // Major continental arteries (`river_a`) can carve dramatic gorges across continents,
        // while secondary tributaries (`river_b`) naturally peter out on high alpine massifs
        // so mountain ranges remain majestic and unbroken.
        let river_a = noise2(rx / 2600.0, rz / 2600.0, self.river_a_seed).abs();
        let trib_suppress = 1.0 + smoothstep(0.25, 0.65, chain_mask) * 3.5;
        let river_b =
            noise2(rx / 1750.0, rz / 1750.0, self.river_b_seed).abs() * 1.42 * trib_suppress;
        let river_dist = river_a.min(river_b);

        // Rivers widen gracefully into estuaries as they meet the ocean coast.
        let estuary_boost = 1.0 + 0.50 * smoothstep(0.15, 0.0, continent.max(0.0));
        let channel_w = 0.0115 * estuary_boost;
        let bank_w = 0.026 * estuary_boost;
        let valley_w = 0.084 * estuary_boost;

        let mut is_river = false;
        let mut bank_factor = 0.0f32;

        if !is_ocean && river_dist < valley_w {
            let valley_blend = smoothstep(valley_w, bank_w, river_dist);
            // Carve a sweeping terraced valley floor down toward Y=65..72 around the river.
            let valley_floor = f64::from(SEA_LEVEL)
                + 2.0
                + (fbm2(fx / 260.0, fz / 260.0, self.detail_seed ^ 0x19, 2) * 0.5 + 0.5) * 6.0;
            let valley_strength = valley_blend * smoothstep(0.0, 0.05, continent);
            height = lerp(height, valley_floor.min(height), valley_strength * 0.92);

            // Sandy/alluvial riverbank apron.
            let b_prox = smoothstep(valley_w * 0.62, channel_w, river_dist);
            bank_factor = (b_prox as f32).clamp(0.0, 1.0);

            if river_dist < bank_w {
                let channel_t = smoothstep(bank_w, channel_w * 0.45, river_dist);
                // Deep navigable channel (Y=55..59, 4-8 blocks deep for cogs & barges).
                let river_bed = f64::from(SEA_LEVEL) - 6.5 + (1.0 - channel_t) * 3.0;
                height = lerp(height, river_bed, channel_t);
                if height < f64::from(SEA_LEVEL) - 0.25 {
                    is_river = true;
                }
            }
        }

        // Organic coastal beaches along gentle shorelines (modulated so headlands stay grassy/rocky).
        let beach_var = 0.5 + 0.5 * noise2(fx / 360.0, fz / 360.0, self.detail_seed ^ 0x4C0A);
        let beach_band = 0.016 + 0.024 * beach_var;
        if !is_ocean && continent < beach_band && height <= f64::from(SEA_LEVEL) + 4.5 {
            let coast_prox = smoothstep(beach_band, 0.0, continent) as f32;
            bank_factor = bank_factor.max(coast_prox);
        }

        let surface_y = (height.round() as i32).clamp(-56, 308);
        let altitude_drop = ((surface_y - 92).max(0) as f64) * 0.0072;
        let effective_temp = (temp_base - altitude_drop) as f32;
        let moisture_f32 = moisture as f32;
        let badlands_f32 = badlands_w as f32;
        let desert_f32 = desert_w as f32;

        let biome_id = choose_biome(
            surface_y,
            is_ocean,
            is_river,
            bank_factor,
            badlands_f32,
            desert_f32,
            effective_temp,
            moisture_f32,
            continent as f32,
        );

        ColumnSample {
            surface_y,
            is_ocean,
            is_river,
            bank_factor,
            badlands_weight: badlands_f32,
            desert_weight: desert_f32,
            effective_temp,
            moisture: moisture_f32,
            biome_id,
        }
    }

    /// Fast surface height query for structure placement (`NoiseHeightSampler`).
    #[inline]
    #[must_use]
    pub fn surface_height(&self, x: i32, z: i32) -> i32 {
        self.sample_column(x, z).surface_y
    }

    /// Biome query for `populate_biomes` at block coordinates `(x, y, z)`.
    #[inline]
    #[must_use]
    pub fn sample_biome_id(&self, x: i32, _y: i32, z: i32) -> u8 {
        self.sample_column(x, z).biome_id
    }

    /// Evaluates fast 3D underground cave density at world `(x, y, z)`.
    /// Returns `< 0.0` for carved dry cave air, `>= 0.0` for solid rock.
    #[inline]
    #[must_use]
    pub fn sample_cave_density(&self, x: i32, y: i32, z: i32) -> f32 {
        let fx = f64::from(x);
        let fy = f64::from(y);
        let fz = f64::from(z);

        // 1. Interconnected ridged spaghetti cave tunnels across the whole underground.
        let s1 = noise3(fx / 46.0, fy / 32.0, fz / 46.0, self.cave_spag_a_seed).abs();
        let s2 = noise3(fx / 46.0, fy / 32.0, fz / 46.0, self.cave_spag_b_seed).abs();
        let tunnel_r = s1.hypot(s2);
        // Carve smooth interconnected tunnels where both noise sheets cross zero.
        let tunnel_density = (tunnel_r - 0.135) as f32;

        // 2. Large dramatic underground cheese caverns below Y=36.
        let cheese_density = if y < 40 {
            let depth_bias = smoothstep(40.0, 12.0, fy) * 0.12;
            let c = fbm3(fx / 84.0, fy / 52.0, fz / 84.0, self.cave_cheese_seed, 2);
            (0.42 - depth_bias - c) as f32
        } else {
            1.0
        };

        tunnel_density.min(cheese_density)
    }

    /// Picks a scenic, solid, non-ocean/non-river spawn column near `(0, 0)`.
    #[must_use]
    pub fn find_spawn_position(&self) -> (i32, i32, i32) {
        let mut best = (0, 70, 0);
        let mut best_score = f32::NEG_INFINITY;
        // Spiral out up to 768 blocks in 24-block steps to find a scenic flat valley/plain.
        for ring in 0..=32i32 {
            let step = ring * 24;
            let candidates = if ring == 0 {
                vec![(0, 0)]
            } else {
                vec![
                    (step, 0),
                    (-step, 0),
                    (0, step),
                    (0, -step),
                    (step, step),
                    (-step, step),
                    (step, -step),
                    (-step, -step),
                ]
            };
            for (cx, cz) in candidates {
                let col = self.sample_column(cx, cz);
                if col.is_ocean || col.is_river || col.surface_y < SEA_LEVEL + 1 {
                    continue;
                }
                if col.surface_y > 115 {
                    continue;
                }
                let h_x = self.sample_column(cx + 4, cz).surface_y;
                let h_z = self.sample_column(cx, cz + 4).surface_y;
                let slope = ((col.surface_y - h_x).abs() + (col.surface_y - h_z).abs()) as f32;
                let flatness = 12.0 - slope;
                let scenic_temp = 1.0 - (col.effective_temp - 0.15).abs();
                let proximity = -((cx * cx + cz * cz) as f32).sqrt() * 0.008;
                let score = flatness + scenic_temp * 4.0 + proximity;
                if score > best_score {
                    best_score = score;
                    best = (cx, col.surface_y + 1, cz);
                }
            }
            if best_score > 11.0 {
                break;
            }
        }
        best
    }

    /// Computes slope-aware geological strata surface blocks for a column at `(x, z)`.
    /// Returns `(top_id, under_id, deep_id, underwater_id, surface_depth, is_badlands)`.
    #[must_use]
    pub fn surface_palette(
        col: &ColumnSample,
        slope: f32,
        x: i32,
        z: i32,
    ) -> (
        BlockStateId,
        BlockStateId,
        BlockStateId,
        BlockStateId,
        u8,
        bool,
    ) {
        let stone = Block::STONE.default_state.id;
        let andesite = Block::ANDESITE.default_state.id;
        let grass = Block::GRASS_BLOCK.default_state.id;
        let dirt = Block::DIRT.default_state.id;
        let coarse_dirt = Block::COARSE_DIRT.default_state.id;
        let sand = Block::SAND.default_state.id;
        let sandstone = Block::SANDSTONE.default_state.id;
        let red_sand = Block::RED_SAND.default_state.id;
        let gravel = Block::GRAVEL.default_state.id;
        let snow_block = Block::SNOW_BLOCK.default_state.id;
        let podzol = Block::PODZOL.default_state.id;
        let mud = Block::MUD.default_state.id;
        let clay = Block::CLAY.default_state.id;

        // 1. Stepped Terracotta Badlands ridges (dramatic horizontal bands!).
        if col.badlands_weight > 0.30
            || col.biome_id == Biome::BADLANDS.id
            || col.biome_id == Biome::ERODED_BADLANDS.id
            || col.biome_id == Biome::WOODED_BADLANDS.id
        {
            return (red_sand, red_sand, stone, red_sand, 10, true);
        }

        // 2. Riverbeds & ocean floors.
        if col.is_ocean || col.is_river {
            let bed = if col.desert_weight > 0.30 || col.effective_temp > 0.35 {
                sand
            } else if fast_pos_hash(x >> 2, 0, z >> 2).trailing_zeros() >= 3 && col.is_river {
                clay
            } else if col.surface_y > 54 {
                sand
            } else {
                gravel
            };
            let sub = if bed == sand { sandstone } else { stone };
            return (bed, sub, stone, bed, 3, false);
        }

        // 3. Steep geological rock cliffs (ReTerraForged signature!).
        if slope >= 2.25 {
            if col.desert_weight > 0.40 {
                return (sandstone, sandstone, stone, sand, 4, false);
            }
            let rock = if ((col.surface_y + ((x ^ z) & 3)) & 7) < 2 {
                andesite
            } else {
                stone
            };
            return (rock, stone, stone, gravel, 2, false);
        }

        // 4. High alpine snowcaps & jagged mountain crests.
        if col.surface_y >= 152 && col.effective_temp < 0.12 {
            if slope >= 1.45 {
                return (stone, stone, stone, gravel, 2, false);
            }
            return (snow_block, stone, stone, gravel, 3, false);
        }

        // 5. Desert dunes & sandy river valleys / coastal beaches.
        if col.desert_weight > 0.35 || col.biome_id == Biome::DESERT.id {
            return (sand, sand, sandstone, sand, 4, false);
        }
        if col.bank_factor > 0.42 && col.surface_y <= SEA_LEVEL + 5 && slope < 1.3 {
            let bank = if col.effective_temp < -0.35 {
                gravel
            } else {
                sand
            };
            let sub = if bank == sand { sandstone } else { stone };
            return (bank, sub, stone, bank, 3, false);
        }

        // 6. Medium talus slopes (gravel/coarse dirt apron at mountain bases).
        if slope >= 1.40 {
            let talus = if col.surface_y >= 112 {
                gravel
            } else {
                coarse_dirt
            };
            return (talus, stone, stone, gravel, 3, false);
        }

        // 7. Biome-specific valley, forest, taiga, and swamp soils.
        if col.biome_id == Biome::OLD_GROWTH_PINE_TAIGA.id
            || col.biome_id == Biome::OLD_GROWTH_SPRUCE_TAIGA.id
        {
            return (podzol, dirt, stone, gravel, 4, false);
        }
        if col.biome_id == Biome::MANGROVE_SWAMP.id {
            return (mud, mud, stone, mud, 4, false);
        }
        if col.biome_id == Biome::SNOWY_SLOPES.id
            || col.biome_id == Biome::FROZEN_PEAKS.id
            || col.biome_id == Biome::GROVE.id
        {
            return (snow_block, dirt, stone, gravel, 3, false);
        }
        if col.biome_id == Biome::JAGGED_PEAKS.id
            || col.biome_id == Biome::STONY_PEAKS.id
            || col.biome_id == Biome::STONY_SHORE.id
        {
            return (stone, stone, stone, gravel, 2, false);
        }

        (grass, dirt, stone, gravel, 4, false)
    }

    /// Earthy 16-band badlands terracotta strata LUT tilted subtly across `(x, z)`.
    #[inline]
    #[must_use]
    pub const fn badlands_strata_block(x: i32, y: i32, z: i32) -> BlockStateId {
        const BANDS: [&Block; 16] = [
            &Block::TERRACOTTA,
            &Block::ORANGE_TERRACOTTA,
            &Block::TERRACOTTA,
            &Block::YELLOW_TERRACOTTA,
            &Block::TERRACOTTA,
            &Block::BROWN_TERRACOTTA,
            &Block::RED_TERRACOTTA,
            &Block::ORANGE_TERRACOTTA,
            &Block::TERRACOTTA,
            &Block::LIGHT_GRAY_TERRACOTTA,
            &Block::TERRACOTTA,
            &Block::RED_TERRACOTTA,
            &Block::BROWN_TERRACOTTA,
            &Block::ORANGE_TERRACOTTA,
            &Block::WHITE_TERRACOTTA,
            &Block::TERRACOTTA,
        ];
        // Gentle geological wave so strata bands dip naturally across ridge faces.
        let tilt = ((x >> 4) + (z >> 5)) & 3;
        let idx = (y + tilt).rem_euclid(16) as usize;
        BANDS[idx].default_state.id
    }
}

#[expect(clippy::too_many_arguments, clippy::too_many_lines)]
fn choose_biome(
    surface_y: i32,
    is_ocean: bool,
    is_river: bool,
    bank_factor: f32,
    badlands_w: f32,
    desert_w: f32,
    effective_temp: f32,
    moisture: f32,
    continent: f32,
) -> u8 {
    if is_ocean {
        let deep = surface_y < 46;
        return if effective_temp < -0.45 {
            if deep {
                Biome::DEEP_FROZEN_OCEAN.id
            } else {
                Biome::FROZEN_OCEAN.id
            }
        } else if effective_temp < -0.10 {
            if deep {
                Biome::DEEP_COLD_OCEAN.id
            } else {
                Biome::COLD_OCEAN.id
            }
        } else if effective_temp < 0.25 {
            if deep {
                Biome::DEEP_OCEAN.id
            } else {
                Biome::OCEAN.id
            }
        } else if effective_temp < 0.50 {
            if deep {
                Biome::DEEP_LUKEWARM_OCEAN.id
            } else {
                Biome::LUKEWARM_OCEAN.id
            }
        } else {
            Biome::WARM_OCEAN.id
        };
    }

    if is_river {
        return if effective_temp < -0.42 {
            Biome::FROZEN_RIVER.id
        } else {
            Biome::RIVER.id
        };
    }

    // High alpine mountain peaks & upper slopes.
    if surface_y >= 172 {
        return if effective_temp < -0.15 {
            Biome::FROZEN_PEAKS.id
        } else if effective_temp < 0.15 {
            Biome::JAGGED_PEAKS.id
        } else {
            Biome::STONY_PEAKS.id
        };
    }
    if surface_y >= 134 {
        return if effective_temp < -0.18 {
            Biome::SNOWY_SLOPES.id
        } else if effective_temp < 0.05 {
            Biome::GROVE.id
        } else if moisture > 0.12 {
            Biome::CHERRY_GROVE.id
        } else {
            Biome::MEADOW.id
        };
    }

    // Coastal beaches.
    if continent < 0.055 && bank_factor > 0.45 && surface_y <= SEA_LEVEL + 5 {
        return if effective_temp < -0.35 {
            Biome::SNOWY_BEACH.id
        } else {
            Biome::BEACH.id
        };
    }

    // Badlands & deserts.
    if badlands_w > 0.30 {
        return if surface_y >= 118 {
            Biome::WOODED_BADLANDS.id
        } else if badlands_w > 0.65 {
            Biome::ERODED_BADLANDS.id
        } else {
            Biome::BADLANDS.id
        };
    }
    if desert_w > 0.35 {
        return Biome::DESERT.id;
    }

    // Hot & humid provinces.
    if effective_temp > 0.32 {
        if moisture < 0.08 {
            return Biome::SAVANNA.id;
        }
        if surface_y <= SEA_LEVEL + 4 && moisture > 0.42 {
            return Biome::MANGROVE_SWAMP.id;
        }
        return if moisture > 0.45 {
            Biome::BAMBOO_JUNGLE.id
        } else if moisture > 0.24 {
            Biome::JUNGLE.id
        } else {
            Biome::SPARSE_JUNGLE.id
        };
    }

    // Cold / boreal provinces.
    if effective_temp < -0.26 {
        return if moisture < -0.12 {
            Biome::SNOWY_PLAINS.id
        } else if effective_temp < -0.48 {
            Biome::SNOWY_TAIGA.id
        } else if moisture > 0.34 {
            Biome::OLD_GROWTH_SPRUCE_TAIGA.id
        } else if moisture > 0.15 {
            Biome::OLD_GROWTH_PINE_TAIGA.id
        } else {
            Biome::TAIGA.id
        };
    }

    // Temperate heartlands (plains, meadows, lush forests, cherry benches, river swamps).
    if surface_y <= SEA_LEVEL + 3 && moisture > 0.38 {
        return Biome::SWAMP.id;
    }
    if moisture < -0.18 {
        if surface_y > 96 {
            Biome::MEADOW.id
        } else if effective_temp > 0.12 {
            Biome::SUNFLOWER_PLAINS.id
        } else {
            Biome::PLAINS.id
        }
    } else if moisture < 0.04 {
        if surface_y > 105 && effective_temp > 0.02 {
            Biome::CHERRY_GROVE.id
        } else {
            Biome::PLAINS.id
        }
    } else if moisture < 0.22 {
        Biome::BIRCH_FOREST.id
    } else if moisture < 0.40 {
        if effective_temp > 0.10 {
            Biome::FLOWER_FOREST.id
        } else {
            Biome::FOREST.id
        }
    } else {
        Biome::DARK_FOREST.id
    }
}

// ---------------------------------------------------------------------------
// Fast deterministic pure-Rust 2D/3D gradient noise & geological shaping math
// ---------------------------------------------------------------------------

#[inline]
#[must_use]
pub const fn fast_pos_hash(x: i32, y: i32, z: i32) -> u32 {
    let h = (x as u32).wrapping_mul(374_761_393)
        ^ (y as u32).wrapping_mul(668_265_263)
        ^ (z as u32).wrapping_mul(2_147_483_647);
    let h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^ (h >> 16)
}

#[inline]
fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

#[inline]
fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn fade(t: f64) -> f64 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Smooth geological plateau terracing (used for stepped badlands & canyon ledges).
#[inline]
fn terrace(h: f64, step: f64, sharpness: f64) -> f64 {
    let scaled = h / step;
    let base = scaled.floor();
    let frac = scaled - base;
    let s = smoothstep(
        0.5 - (1.0 - sharpness) * 0.5,
        0.5 + (1.0 - sharpness) * 0.5,
        frac,
    );
    (base + lerp(frac, s, sharpness)) * step
}

#[inline]
const fn hash2(ix: i32, iz: i32, seed: u64) -> u64 {
    let mut h = seed
        ^ (ix as i64 as u64).wrapping_mul(0x517C_C1B7_2722_0A95)
        ^ (iz as i64 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^ (h >> 27)
}

#[inline]
fn grad2(ix: i32, iz: i32, dx: f64, dz: f64, seed: u64) -> f64 {
    // 8 unit-length isotropic gradients (4 cardinal + 4 diagonal).
    const INV_SQRT2: f64 = std::f64::consts::FRAC_1_SQRT_2;
    match (hash2(ix, iz, seed) & 7) as u8 {
        0 => dx,
        1 => -dx,
        2 => dz,
        3 => -dz,
        4 => (dx + dz) * INV_SQRT2,
        5 => (dx - dz) * INV_SQRT2,
        6 => (-dx + dz) * INV_SQRT2,
        _ => (-dx - dz) * INV_SQRT2,
    }
}

/// Deterministic 2D Perlin gradient noise in `[-1.0, 1.0]`.
#[inline]
fn noise2(x: f64, z: f64, seed: u64) -> f64 {
    let x0 = x.floor();
    let z0 = z.floor();
    let ix = x0 as i32;
    let iz = z0 as i32;
    let fx = x - x0;
    let fz = z - z0;
    let u = fade(fx);
    let v = fade(fz);

    let n00 = grad2(ix, iz, fx, fz, seed);
    let n10 = grad2(ix + 1, iz, fx - 1.0, fz, seed);
    let n01 = grad2(ix, iz + 1, fx, fz - 1.0, seed);
    let n11 = grad2(ix + 1, iz + 1, fx - 1.0, fz - 1.0, seed);

    lerp(lerp(n00, n10, u), lerp(n01, n11, u), v) * 1.414
}

fn fbm2(mut x: f64, mut z: f64, seed: u64, octaves: u8) -> f64 {
    let mut sum = 0.0;
    let mut amp = 0.5;
    let mut norm = 0.0;
    let mut s = seed;
    for _ in 0..octaves {
        sum += noise2(x, z, s) * amp;
        norm += amp;
        x = x * 2.03 + 17.3;
        z = z * 2.03 - 11.7;
        amp *= 0.5;
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    }
    sum / norm
}

/// Classic ridged multifractal in `[0.0, 1.0]`.
fn ridged_fbm2(mut x: f64, mut z: f64, seed: u64, octaves: u8) -> f64 {
    let mut sum = 0.0;
    let mut amp = 0.5;
    let mut norm = 0.0;
    let mut s = seed;
    for _ in 0..octaves {
        let r = 1.0 - noise2(x, z, s).abs().min(1.0);
        sum += r * r * amp;
        norm += amp;
        x = x * 2.07 + 23.1;
        z = z * 2.07 - 19.4;
        amp *= 0.5;
        s = s.wrapping_add(0x517C_C1B7_2722_0A95);
    }
    sum / norm
}

/// Weight-modulated eroded ridged multifractal: high ridges get sharp rocky spurs while
/// lower valley troughs erode smooth and concave (`ReTerraForged` alpine mountain look).
fn eroded_ridged_fbm2(mut x: f64, mut z: f64, seed: u64, octaves: u8) -> f64 {
    let mut sum = 0.0;
    let mut amp = 0.5;
    let mut norm = 0.0;
    let mut weight = 1.0;
    let mut s = seed;
    for _ in 0..octaves {
        let mut signal = 1.0 - noise2(x, z, s).abs().min(1.0);
        signal = signal * signal * weight;
        weight = (signal * 1.85).clamp(0.15, 1.0);
        sum += signal * amp;
        norm += amp;
        x = x * 2.11 + 31.7;
        z = z * 2.11 - 27.3;
        amp *= 0.48;
        s = s.wrapping_add(0xBF58_476D_1CE4_E5B9);
    }
    (sum / norm).clamp(0.0, 1.0)
}

#[inline]
const fn hash3(ix: i32, iy: i32, iz: i32, seed: u64) -> u64 {
    let mut h = seed
        ^ (ix as i64 as u64).wrapping_mul(0x517C_C1B7_2722_0A95)
        ^ (iy as i64 as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ (iz as i64 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h = (h ^ (h >> 30)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ (h >> 27)
}

#[inline]
fn grad3(ix: i32, iy: i32, iz: i32, dx: f64, dy: f64, dz: f64, seed: u64) -> f64 {
    match (hash3(ix, iy, iz, seed) & 15) as u8 {
        0 | 12 => dx + dy,
        1 | 13 => -dx + dy,
        2 => dx - dy,
        3 => -dx - dy,
        4 => dx + dz,
        5 => -dx + dz,
        6 => dx - dz,
        7 => -dx - dz,
        8 => dy + dz,
        9 | 14 => -dy + dz,
        10 => dy - dz,
        _ => -dy - dz,
    }
}

#[inline]
fn noise3(x: f64, y: f64, z: f64, seed: u64) -> f64 {
    let x0 = x.floor();
    let y0 = y.floor();
    let z0 = z.floor();
    let ix = x0 as i32;
    let iy = y0 as i32;
    let iz = z0 as i32;
    let fx = x - x0;
    let fy = y - y0;
    let fz = z - z0;
    let u = fade(fx);
    let v = fade(fy);
    let w = fade(fz);

    let n000 = grad3(ix, iy, iz, fx, fy, fz, seed);
    let n100 = grad3(ix + 1, iy, iz, fx - 1.0, fy, fz, seed);
    let n010 = grad3(ix, iy + 1, iz, fx, fy - 1.0, fz, seed);
    let n110 = grad3(ix + 1, iy + 1, iz, fx - 1.0, fy - 1.0, fz, seed);
    let n001 = grad3(ix, iy, iz + 1, fx, fy, fz - 1.0, seed);
    let n101 = grad3(ix + 1, iy, iz + 1, fx - 1.0, fy, fz - 1.0, seed);
    let n011 = grad3(ix, iy + 1, iz + 1, fx, fy - 1.0, fz - 1.0, seed);
    let n111 = grad3(ix + 1, iy + 1, iz + 1, fx - 1.0, fy - 1.0, fz - 1.0, seed);

    let nx00 = lerp(n000, n100, u);
    let nx10 = lerp(n010, n110, u);
    let nx01 = lerp(n001, n101, u);
    let nx11 = lerp(n011, n111, u);
    lerp(lerp(nx00, nx10, v), lerp(nx01, nx11, v), w)
}

fn fbm3(mut x: f64, mut y: f64, mut z: f64, seed: u64, octaves: u8) -> f64 {
    let mut sum = 0.0;
    let mut amp = 0.5;
    let mut norm = 0.0;
    let mut s = seed;
    for _ in 0..octaves {
        sum += noise3(x, y, z, s) * amp;
        norm += amp;
        x = x * 2.02 + 13.7;
        y = y * 2.02 - 7.3;
        z = z * 2.02 + 19.1;
        amp *= 0.5;
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    }
    sum / norm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continental_macro_geography_invariants() {
        let terrain = ContinentalTerrain::new(12_345_678);
        let (sx, sy, sz) = terrain.find_spawn_position();
        let spawn_col = terrain.sample_column(sx, sz);
        assert!(!spawn_col.is_ocean, "spawn must not be in ocean");
        assert!(!spawn_col.is_river, "spawn must not be in river");
        assert!(
            sy > SEA_LEVEL && sy <= 120,
            "spawn Y should be scenic dry land, got {sy}"
        );

        // Survey an 8192x8192 world region on a 32-block grid (256x256 samples).
        let mut ocean_cnt = 0usize;
        let mut land_cnt = 0usize;
        let mut river_cnt = 0usize;
        let mut badlands_cnt = 0usize;
        let mut desert_cnt = 0usize;
        let mut mountain_cnt = 0usize;
        let mut max_y = i32::MIN;
        let mut min_y = i32::MAX;

        for gz in -128..128i32 {
            for gx in -128..128i32 {
                let col = terrain.sample_column(gx * 32, gz * 32);
                max_y = max_y.max(col.surface_y);
                min_y = min_y.min(col.surface_y);
                if col.is_ocean {
                    ocean_cnt += 1;
                } else {
                    land_cnt += 1;
                }
                if col.is_river {
                    river_cnt += 1;
                }
                if col.badlands_weight > 0.30 {
                    badlands_cnt += 1;
                }
                if col.desert_weight > 0.35 {
                    desert_cnt += 1;
                }
                if col.surface_y >= 150 {
                    mountain_cnt += 1;
                }
            }
        }

        let total = ocean_cnt + land_cnt;
        let land_pct = (land_cnt as f64 / total as f64) * 100.0;
        assert!(
            (25.0..=80.0).contains(&land_pct),
            "expected balanced continents + oceans, got {land_pct:.1}% land"
        );
        assert!(
            river_cnt > 100,
            "expected navigable rivers, got {river_cnt}"
        );
        assert!(
            max_y >= 175,
            "expected towering alpine mountain peaks, got max_y={max_y}"
        );
        assert!(min_y <= 40, "expected deep ocean basins, got min_y={min_y}");
        assert!(
            badlands_cnt > 20,
            "expected terracotta badlands massifs, got {badlands_cnt}"
        );
        assert!(
            desert_cnt > 50,
            "expected sweeping desert dunes, got {desert_cnt}"
        );
        assert!(
            mountain_cnt > 50,
            "expected substantial alpine chains, got {mountain_cnt}"
        );
    }

    #[test]
    #[ignore = "writes shaded-relief continental map PPM to CONTINENTAL_MAP_OUT"]
    fn dump_continental_relief_map() {
        use std::collections::BTreeMap;
        use std::io::Write;

        let out_path =
            std::env::var("CONTINENTAL_MAP_OUT").unwrap_or_else(|_| "/tmp/continental.ppm".into());
        let seed: u64 = std::env::var("CONTINENTAL_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(12_345_678);
        let terrain = ContinentalTerrain::new(seed);

        // 768x768 pixels at 12 blocks/pixel = 9,216 x 9,216 blocks centered on origin!
        let size = 768usize;
        let step = 12i32;
        let half = (size as i32) / 2;

        let mut cols = Vec::with_capacity(size * size);
        let mut ocean = 0usize;
        let mut river = 0usize;
        let mut max_y = i32::MIN;
        let mut min_y = i32::MAX;
        let mut over_150 = 0usize;
        let mut over_200 = 0usize;
        let mut biomes: BTreeMap<&'static str, usize> = BTreeMap::new();

        for pz in 0..size {
            let wz = (pz as i32 - half) * step;
            for px in 0..size {
                let wx = (px as i32 - half) * step;
                let c = terrain.sample_column(wx, wz);
                if c.is_ocean {
                    ocean += 1;
                }
                if c.is_river {
                    river += 1;
                }
                max_y = max_y.max(c.surface_y);
                min_y = min_y.min(c.surface_y);
                if c.surface_y >= 150 {
                    over_150 += 1;
                }
                if c.surface_y >= 200 {
                    over_200 += 1;
                }
                let bname = Biome::from_id(c.biome_id).map_or("unknown", |b| b.registry_id);
                *biomes.entry(bname).or_insert(0) += 1;
                cols.push(c);
            }
        }

        let mut rgb = vec![0u8; size * size * 3];
        for pz in 0..size {
            for px in 0..size {
                let idx = pz * size + px;
                let c = cols[idx];
                let h_l = cols[pz * size + px.saturating_sub(1)].surface_y;
                let h_r = cols[pz * size + (px + 1).min(size - 1)].surface_y;
                let h_u = cols[pz.saturating_sub(1) * size + px].surface_y;
                let h_d = cols[(pz + 1).min(size - 1) * size + px].surface_y;
                let gx = (h_r - h_l) as f32 / (2.0 * step as f32);
                let gz = (h_d - h_u) as f32 / (2.0 * step as f32);
                // Sun from NW for crisp hillshading.
                let shade = (0.78 - gx * 0.48 - gz * 0.48).clamp(0.32, 1.28);

                let base: [f32; 3] = if c.is_ocean {
                    let depth = ((SEA_LEVEL - c.surface_y) as f32 / 38.0).clamp(0.0, 1.0);
                    [
                        34.0 * (1.0 - depth * 0.65),
                        88.0 * (1.0 - depth * 0.55),
                        152.0 * (1.0 - depth * 0.30),
                    ]
                } else if c.is_river {
                    [44.0, 118.0, 178.0]
                } else if c.badlands_weight > 0.30 {
                    // Terracotta strata colors modulated by elevation band.
                    match c.surface_y.rem_euclid(5) {
                        0 => [198.0, 102.0, 62.0],
                        1 => [174.0, 74.0, 48.0],
                        2 => [216.0, 146.0, 82.0],
                        3 => [156.0, 86.0, 56.0],
                        _ => [206.0, 122.0, 76.0],
                    }
                } else if c.surface_y >= 152 && c.effective_temp < 0.12 {
                    [236.0, 242.0, 248.0]
                } else if gx.hypot(gz) >= 0.42 {
                    [126.0, 128.0, 132.0]
                } else if c.desert_weight > 0.35 {
                    [224.0, 206.0, 150.0]
                } else if c.bank_factor > 0.42 && c.surface_y <= SEA_LEVEL + 5 {
                    [216.0, 204.0, 158.0]
                } else if c.effective_temp < -0.35 {
                    [198.0, 214.0, 224.0]
                } else if c.effective_temp < -0.05 {
                    [58.0, 104.0, 74.0]
                } else if c.moisture > 0.32 && c.effective_temp > 0.25 {
                    [48.0, 132.0, 58.0]
                } else if c.moisture > 0.05 {
                    [66.0, 126.0, 64.0]
                } else if c.effective_temp > 0.22 {
                    [156.0, 166.0, 86.0]
                } else {
                    [114.0, 164.0, 78.0]
                };

                let mult = if c.is_ocean || c.is_river { 1.0 } else { shade };
                rgb[idx * 3] = (base[0] * mult).clamp(0.0, 255.0) as u8;
                rgb[idx * 3 + 1] = (base[1] * mult).clamp(0.0, 255.0) as u8;
                rgb[idx * 3 + 2] = (base[2] * mult).clamp(0.0, 255.0) as u8;
            }
        }

        // Mark spawn position with a bright crimson 5x5 crosshair.
        let (sx, sy, sz) = terrain.find_spawn_position();
        let spx = ((sx / step) + half).clamp(2, size as i32 - 3) as usize;
        let spz = ((sz / step) + half).clamp(2, size as i32 - 3) as usize;
        for d in -4..=4i32 {
            for &(px, pz) in &[
                ((spx as i32 + d) as usize, spz),
                (spx, (spz as i32 + d) as usize),
            ] {
                let i = (pz * size + px) * 3;
                rgb[i] = 255;
                rgb[i + 1] = 40;
                rgb[i + 2] = 40;
            }
        }

        let mut file = std::fs::File::create(&out_path).expect("create map ppm");
        write!(file, "P6\n{size} {size}\n255\n").expect("write ppm header");
        file.write_all(&rgb).expect("write ppm pixels");

        let total = size * size;
        let mut sorted: Vec<_> = biomes.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1));
        eprintln!(
            "CONTINENTAL MAP ({}x{} blocks, seed={}): spawn=({},{},{}) ocean={:.1}% land={:.1}% river={:.2}% min_y={} max_y={} >=150={:.2}% >=200={:.2}%",
            size as i32 * step,
            size as i32 * step,
            seed,
            sx,
            sy,
            sz,
            ocean as f64 * 100.0 / total as f64,
            (total - ocean) as f64 * 100.0 / total as f64,
            river as f64 * 100.0 / total as f64,
            min_y,
            max_y,
            over_150 as f64 * 100.0 / total as f64,
            over_200 as f64 * 100.0 / total as f64,
        );
        eprintln!("Top biomes:");
        for (name, cnt) in sorted.iter().take(18) {
            eprintln!("  {name:28} {:5.2}%", *cnt as f64 * 100.0 / total as f64);
        }
    }
}
