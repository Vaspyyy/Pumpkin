<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/02-TERRAIN-AND-LOD-REWRITE.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 02 — Versioned Terrain, Progression Rings & Far-LOD Landmarks

This document specifies **Phase A**: evolving our existing pure-Rust ReTerraForged 0.0.36 engine (`crates/pumpkin-reterraforged/`) into a **versioned, Guildmark-native terrain & far-LOD generator** shared by PunyPumpkin and PunyHorizon via one canonical Git-pinned crate.

---

## 1. Current Verified Baseline (`WorldgenVersion::V1`)

As of the baseline commit, `crates/pumpkin-reterraforged/` already delivers:
- **1,024-tall Overworld:** `min_y = -64`, `height = 1024`, `max_y = 959`, `sea_level = 63`, `cloud_height = 560.33`.
- **ReTerraForged 0.0.36 Pipeline:** `AdvancedContinent` (ocean/coast/inland continents + `SimpleRiverGenerator` branching rivers, lakes, wetlands, estuaries), `RegionModule` + all 13 `Populators` + `makeFancy` 5x5 ridge erosion + `VolcanoPopulator`, pixel-exact 256x256 `biomes.png` Whittaker climate, single-flight 128x128 hydraulic droplet `Erosion` + `Smoothing` + `Steepness` + `BeachDetect` + `SteepShores` tiles, and `StrataEngine` cliff/scree/snow geology.
- **Performance:** `142.5 ch/s` concurrent generation (`849 ms` in `1b_worldgen_concurrent`), TLS 5x5 grid & Voronoi caches, single-flight `OnceLock` tile/river dedup, and `165.1 KiB -> 8.3 KiB` (`19.9x`) wire compression.
- **Paired Far-LODs:** `punypumpkin:continental_lod` v2 streams `[version=2u8, seed: u64, min_y: i32, height: i32]` so PunyHorizon renders exact eroded tiles (`width <= 16`) and fast un-tiled `sample_column_fast_lod` (`width >= 32`) out to 256–512+ chunks.

---

## 2. Versioned Worldgen Determinism (Protecting Existing Chronicles)

> **Hard Invariant:** Improving terrain formulas, river widths, climate thresholds, or landmark layouts in future releases must **NEVER** silently alter newly generated chunks or far-LODs inside an existing Chronicle.

### How `WorldgenVersion` Works
1. **Immutable Birth Version:** When a new Chronicle is created, `world_meta.worldgen_version` and `guildmark/worldgen_snapshot.json` permanently record the exact `WorldgenVersion` enum and preset parameters used at creation:
   - `WorldgenVersion::V1` (`1`) — Baseline pure-Rust ReTerraForged 0.0.36 (current engine, preserved verbatim for existing test/dev worlds).
   - `WorldgenVersion::V2` (`2`) — **Guildmark Fusion Terrain** (Progression Rings + 14 `RegionKind`s + Deterministic Landmark Site Flattening + Far-LOD Silhouettes + Regional Terrain Features).
   - `WorldgenVersion::V3+` — Any future terrain/climate/landmark math change **must** allocate a new enum variant while leaving `V1` and `V2` math frozen.
2. **Synced Over the Wire (`punypumpkin:continental_lod` v3):**
   ```text
   [version = 3u8]
   [worldgen_version: u32 LE]
   [seed: u64 LE]
   [min_y: i32 LE]
   [height: i32 LE]
   [preset_hash: u64 LE]
   [world_era: u8]
   [built_wonders_mask: u64 LE]
   ```
   PunyHorizon constructs the exact matching `GuildmarkWorld::new(worldgen_version, seed, ...)` so distant 256-chunk LODs always match streamed server chunks with zero cliff walls or height seams.
3. **Golden Vector Regression Tests:** Every shipped `WorldgenVersion` owns an immutable golden test file (`tests/golden_worldgen_v1.json`, `tests/golden_worldgen_v2.json`) pinning `(seed, x, z) -> (surface_y, region_kind, tier, landmark_id, surface_kind)` across 64+ coordinates (spawn, rivers, mountains, capitals, outer sea). CI/agents must **never** modify a shipped version's golden vectors.
4. **Opt-In Migration Policy:** Existing Chronicles stay on their birth `worldgen_version` forever by default. Any future opt-in upgrade tool would have to blend only ungenerated chunks beyond an explicit border ring and never rewrite generated chunks.

---

## 3. Mapping ReTerraForged to Guildmark's 14 `RegionKind`s

Guildmark defines **14 `RegionKind`s** (verified from `io/github/vaspyyy/guildmark/region/RegionKind.kt`): 11 surface regions + 3 underground regions, with **rivers, beaches, and stony shores acting as neutral seams (`None`)** between neighboring regions.

`guildmark-world` computes `RegionKind` deterministically from `RtfColumn` (`biome`, `terrain`, `temperature`, `moisture`, `continent_edge`, `river_mask`, `surface_y`) and cave depth `y` — **the exact same pure function runs on both server and client**.

| `RegionKind` | ID | Fog RGB | Fog Tint | Fog End (blocks) | Map Ink RGB | Music Event (`guildmark:...`) | Primary ReTerraForged Source |
|---|---|---|---|---|---|---|---|
| `HEARTLAND` | `heartland` | `0xF2DFB0` | `0.08` | `0` (clear) | `0x5A4220` | `music.region.heartland` | Temperate plains, meadows, oak/birch woods, fertile river valleys |
| `WILDWOOD` | `wildwood` | `0x4C5E4E` | `0.28` | `460` | `0x2F4A2A` | `music.region.wildwood` | Dark forests, dense taiga, pale/ancient woods |
| `MARSH` | `marsh` | `0x5F6B3C` | `0.50` | `150` | `0x40502A` | `music.region.marsh` | Low-elevation high-moisture wetlands, river deltas, estuaries |
| `FROZEN` | `frozen` | `0xCADCF0` | `0.40` | `300` | `0x3A5A7A` | `music.region.frozen` | Tundra, cold taiga, snow slopes, frozen peaks, frozen ocean |
| `ASHEN` | `ashen` | `0x8C7464` | `0.50` | `210` | `0x6A3420` | `music.region.ashen` | Badlands, volcano/caldera zones, scorched high plateaus |
| `CRAGS` | `crags` | `0x9DA7B2` | `0.18` | `640` | `0x4A4E58` | `music.region.crags` | High alpine ridges, torrid/stony mountain chains, steep cliffs |
| `DUNES` | `dunes` | `0xE2C890` | `0.30` | `380` | `0x7A5A28` | `music.region.dunes` | Hot arid deserts & dune basins |
| `STEPPE` | `steppe` | `0xDCC28A` | `0.14` | `0` (clear) | `0x6E5428` | `music.region.steppe` | Warm dry savannas, windswept grasslands, mesas |
| `JUNGLE` | `jungle` | `0x6C8E5A` | `0.22` | `420` | `0x2E5A2A` | `music.region.jungle` | Hot humid tropical basins & jungle highlands |
| `SEA` | `sea` | `0x90A8C2` | `0.10` | `0` (clear) | `0x2A4A6E` | `music.region.sea` | Open & deep unfrozen ocean (`continent_edge < coast`) |
| `MUSHROOM` | `mushroom` | `0x9C7CA4` | `0.30` | `360` | `0x5A3A60` | `music.region.mushroom` | Rare isolated oceanic fungal islands |
| `CAVERN` *(underground)* | `cavern` | `0x55605A` | `0.12` | `0` | `0x3A3A3A` | *(none)* | Subsurface cave networks (`y < surface_y - 24`) |
| `DEEP` *(underground)* | `deep` | `0x101820` | `0.00` | `0` | `0x1A2A3A` | *(none)* | Deep dark / abyssal strata (`y < -16` in deep zones) |
| `CRYSTAL` *(underground)* | `crystal` | `0x8C6CDA` | `0.42` | `140` | `0x4A2A7A` | `music.region.crystal` | Seed-deterministic deep crystal caverns below select regions |

**Seam Rule:** Columns where `river_mask < seam_threshold` or `terrain == Beach / Coast / River` return `RegionKind::Seam` so named region flood-fills naturally stop at rivers and coastlines (matching `RegionKind.isSeam` in Kotlin).

---

## 4. Radial Progression Rings & Origin Continent Bias (`V2`)

Guildmark's difficulty, quest pay, field bosses, and Dusk Riders scale in **three radial progression tiers** around world origin `(0, 0)` (or deterministic spawn anchor):

```mermaid
flowchart LR
    T1["Tier 1: 0 .. 1,500 blocks\nOrigin Continent\nHEARTLAND + WILDWOOD + Navigable Rivers/Coast"]
    T2["Tier 2: 1,500 .. 3,000 blocks\nMidland Frontier\nMARSH, STEPPE, DUNES, JUNGLE, Foothill CRAGS"]
    T3["Tier 3: 3,000+ blocks\nOuter Realms & High Seas\nASHEN Volcanoes, FROZEN Peaks, High CRAGS, Outer SEA Islands"]

    T1 -->|"Crossing river/pass"| T2 -->|"Crossing mountain chain or ocean"| T3
```

### Deterministic Implementation in `WorldgenVersion::V2`
1. **Guaranteed Dry Origin Continent:** `AdvancedContinent` already centers a continental mass near spawn; `V2` biases the inner `0..1,200` block core toward gentle rolling `HEARTLAND` plains/meadows bordered by `WILDWOOD` forests, with at least one navigable river leading toward a Tier 1/2 coast (so the player's first village, roads, and starter harbour are always scenic and playable — never spawning on a 400-block vertical cliff or barren ocean rock).
2. **Smooth Climate & Landform Modulation by Radius `r = hypot(x, z)`:**
   - **`r < 1,500` (Tier 1):** Dampens extreme volcano/badlands/glacier amplitude smoothly via a C2 Hermite ramp; keeps temperature/moisture in temperate `HEARTLAND`/`WILDWOOD` bands (with occasional coastal `MARSH` edge).
   - **`1,500 <= r < 3,000` (Tier 2):** Full Whittaker climate opens up (`MARSH`, `STEPPE`, `DUNES`, `JUNGLE`, mid-elevation `CRAGS`); mountain scale ramps to full 1,024-tall majesty.
   - **`r >= 3,000` (Tier 3):** Unlocks extreme `ASHEN` volcanic calderas, towering `FROZEN` glaciers/peaks, jagged alpine `CRAGS`, rare `MUSHROOM` islands, and wide Outer `SEA` archipelagos suited for sailing ships (Phase D5).
3. **Zero Artificial Circles:** Apply low-frequency domain warping (`+/- 350` blocks) to `r` before evaluating tier transitions so progression rings follow natural coastlines, rivers, and mountain passes rather than geometric circles on the World Map.

---

## 5. Deterministic Landmark Placement, Site Flattening & Far-LOD Silhouettes

One of the biggest flaws in vanilla Minecraft structure generation is placing cities and villages *after* terrain exists — causing half-buried houses, 40-block stilts, and invisible capitals until you walk within 12 chunks. Because PunyPumpkin and PunyHorizon share `guildmark-world`, **landmarks are part of the heightmap itself.**

### 5.1 Pure-Math Macro Landmark Survey (`guildmark-world::landmarks`)
Using a fast, cached spatial cell grid (evaluated purely from `(worldgen_version, seed)` and coarse `RtfWorld::sample_column_fast_lod`), `guildmark-world` deterministically locates:

| Landmark Type | Grid Spacing / Rules | Heightmap Modification (Pre-Chunk) |
|---|---|---|
| **Capitals** *(from `CapitalPlacement.kt`)* | Macro grid `spacing = 96..128` chunks; `STEP = 12, CELLS = 2, DOMAIN = 32` (64x64 chunk walled domain). Surveys candidate flat/coastal river sites inside each macro cell; picks best dry/harbour site. | Smoothly grades an inner citadel terrace (`r <= 140` blocks), outer district shelf (`r <= 260` blocks), terraced blend skirt (`260..340` blocks), and carves a clean harbour basin where the city meets sea/river. |
| **Villages** | Medium grid (`spacing = 28..40` chunks), excluded from Capital domains and steep cliffs; biased toward `HEARTLAND`, `STEPPE`, `WILDWOOD`, river bends. | Smoothly flattens village square (`r <= 36` blocks) with gentle terraced skirt (`36..64` blocks). |
| **Roads** | Deterministic A* / slope-weighted ridge splines connecting each Village to its nearest Capital and neighboring Villages (evaluated per macro region tile and cached). | Gentle `3..5`-block-wide embankment/cut smoothing vertical jolts (`max_grade <= 1:3`) + bridge abutment shelves at river crossings. |
| **Wardfires** | Placed along roads, mountain passes, coastlines, and outside lairs (~`400..700` blocks apart). | Small `9`-block circular flagstone plateau. |
| **Lairs & Dungeons** | Tier-scaled sites in `WILDWOOD`, `MARSH`, `CRAGS`, `ASHEN`, `FROZEN`. | Entrance clearing or cliff-face courtyard cut. |
| **Era V World-Wonders** | Predetermined dramatic overlooks (peak crest, harbour cape, capital plaza) locked per Chronicle. | Monument foundation plinth; silhouette toggled dynamically by `built_wonders_mask` in `continental_lod` v3! |

### 5.2 Far-LOD Silhouettes in PunyHorizon (`punypumpkin_lod.rs`)
Because PunyHorizon evaluates `guildmark-world` inside `ContinentalLodSource` (both for `width <= 16` eroded tiles and `width >= 32` macro LODs):
- **Capitals on the Horizon:** At `64..256+` chunks away, `ContinentalLodSource` overlays simplified macro voxel silhouettes for each Capital's curtain walls, corner bastions, central keep spire, and harbour lighthouse directly into the LOD column height/color sampler! As the player rides closer and real server chunks stream in, `ServerTerrain` seamlessly swaps the LOD silhouette for the real detailed Capital masonry.
- **Era V World-Wonders:** Checking `(built_wonders_mask & (1 << wonder_id)) != 0` allows a player who builds a Great Lighthouse, Colossus, or Citadel Spire in Era V to literally see their finished Wonder standing against the sky from **200+ chunks away**.
- **Wardfire Beacons:** Active/lit Wardfires (synced via `guildmark:world_map`) can emit subtle distant golden beacon glints at dusk/night in the far-LOD pass.

---

## 6. Regional Ground Blocks & Custom Trees

During PunyPumpkin's surface & feature decoration pass (consuming persistent IDs from `registry_id_map`, see Doc `04`), each `RegionKind` applies Guildmark's signature ground dressings ported from `RegionTerrain.kt` and `data/guildmark/worldgen/`:

| Region | Guildmark Custom Blocks (`guildmark:*`) | Feature Rules |
|---|---|---|
| `MARSH` | `bog_rot`, `bog_lantern`, `cattails` | `marsh_growth`: rotting moss carpets over mud, faintly glowing `bog_lantern` (light `3`), double-high `cattails` in shallow water. |
| `ASHEN` | `ash`, `charred_log`, `ember_vent` | `ashfall`: layered non-melting `ash` drifts, fallen/standing `charred_log` snags, glowing `ember_vent` (light `3`) on volcanic slopes. |
| `FROZEN` | `icicle`, `hoarfrost` | `rime`: hanging `icicle` spears under overhangs/cliffs, `hoarfrost` crust on exposed stone & peaks. |
| `CRYSTAL` *(underground)* | `glimmerstone`, `glimmer_crystal`, `small_glimmer_cluster`, `glimmer_cluster`, `large_glimmer_cluster` | `crystal_growth`: purple bioluminescent crystal veins, pillars, and wall clusters (light `1..6`) inside deep `CRYSTAL` caverns. |
| All Surface Regions | Custom region-tuned tree archetypes | Tall ancient `WILDWOOD` pines/dark oaks, wind-bent `CRAGS` spruce, charred `ASHEN` snags, willow/cypress `MARSH` trees, open `HEARTLAND` meadow oaks & orchards. |
