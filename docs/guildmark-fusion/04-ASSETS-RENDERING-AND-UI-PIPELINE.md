<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/04-ASSETS-RENDERING-AND-UI-PIPELINE.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 04 — Zero-Conversion Assets, Persistent Registries & Client Rendering

This document specifies **Phase C**: consuming Guildmark's existing **241 MB** asset & gameplay data corpus directly in Rust (`guildmark-assets`), preventing save corruption via **persistent namespaced registries**, and building Guildmark's RPG UI, animation, map, and atmosphere systems inside PunyHorizon (`guildmark-client`).

---

## 1. Zero-Conversion Asset & Data Corpus (`/home/ransom/Projekte/Guildmark/src/main/resources/`)

Everything below already exists, is finished, and must be loaded **directly without manual format conversion or re-authoring**:

| Directory | Verified Inventory | Runtime Owner |
|---|---|---|
| `assets/guildmark/sounds/` + `sounds.json` | **`6,668` `.ogg` files** across `32` categories (`ambience, caravan, combat, companion, cook, dragon, dungeon, dusk_rider, faction, fallen_warden, festival, flask, hill_troll, hollow_soldier, homestead, island, magic, marks, mill, music, sea, season, ship, stall, streets, townsfolk, trade, ui, village, voice, wardfire, works`) — includes 20 orchestral music tracks (~47 min) & ~5,481 Kokoro/ElevenLabs voice lines | `guildmark-assets` -> PunyHorizon OGG Vorbis audio engine (lazy-streamed on demand; music streamed from disk, short SFX LRU-cached in RAM) |
| `assets/guildmark/textures/` | **`1,098` HD `.png` textures** (blocks, items, weapons, armor, mobs, NPCs, bosses, ships, UI iron/gold frames, icons, particles) | `guildmark-assets` -> PunyHorizon `wgpu` texture atlas / UI sprite cache |
| `assets/guildmark/animations/` | **`480` JSON keyframe animation clips** across `13` families (`companion, dragon, draught_horse, dusk_rider, fallen_warden, first_person, hill_troll, hollow_soldier, player, renegade, sea, ship, townsfolk`) | `guildmark-assets` -> `guildmark-client` skeletal/part keyframe animator |
| `assets/guildmark/{blockstates,models,items,equipment,particles,font,lang,texts}/` | Blockstates, block/item models, equipment layers, particles, carved fonts, `en_us.json` localization strings, narrative texts | `guildmark-assets` -> PunyHorizon resource overlay + `guildmark-client` text/font renderer |
| `data/guildmark/` | `quest_pool/`, `recipe/`, `trade_set/`, `villager_trade/`, `loot_table/`, `loot_modifiers/`, `cook_roles/`, `damage_type/`, `advancement/`, `tags/`, `worldgen/` | `guildmark-assets` -> `guildmark-server` gameplay data tables (parsed once at boot via `serde`) |

### Zero-Conversion Loading Contract (`guildmark-assets`)
- **Asset Root Resolution:** Both PunyHorizon and PunyPumpkin locate the asset bundle via `--guildmark-assets <dir>` (pointing either to `/home/ransom/Projekte/Guildmark/src/main/resources` during local dev, or to a packed `.guildmark-assets` directory/zip installed by Guildmark Launcher for play).
- **Indexed Lazy Loading:** On startup (cached in `guildmark_assets.idx` keyed by bundle hash/mtime), `guildmark-assets` maps every `guildmark:<path>` resource key to its file offset/path without decoding all 6,668 OGG files upfront — keeping Cold Start fast and Warm Start near-instant.
- **High-Priority Overlay:** In PunyHorizon's resource resolver, `guildmark` namespace lookups resolve directly from `guildmark-assets`, and any `minecraft` namespace overrides shipped by Guildmark take precedence over vanilla 26.3 jar assets.

---

## 2. Persistent Namespaced Registries (Zero Save Corruption)

Guildmark adds **73 custom blocks**, **98 custom items**, **47 custom entity types**, plus custom particles, sounds, and structures (cataloged in `Guildmark/src/main/kotlin/io/github/vaspyyy/guildmark/registry/Mod*.kt`).

> **Hard Invariant:** Never derive persistent chunk/save/wire numeric IDs from Rust enum discriminant order or array index! Adding a new block (#74) or reordering a list must **never** corrupt an existing Chronicle or turn a player's Wardfire into Bog Rot.

### 2.1 Canonical Namespaced Key -> Per-World Persistent ID Table
Every custom registry entry has an immutable, lowercase canonical string key (`guildmark:bog_rot`, `guildmark:wardfire_brazier`, `guildmark:iron_greatsword`, `guildmark:fallen_warden`).

Inside `<world>/guildmark/chronicle.sqlite`, `registry_id_map` stores the permanent mapping for that Chronicle:

```sql
CREATE TABLE registry_id_map (
    kind          TEXT    NOT NULL,   -- 'block' | 'block_state' | 'item' | 'entity' | 'region'
    key           TEXT    NOT NULL,   -- immutable canonical key, e.g. 'guildmark:bog_rot'
    numeric_id    INTEGER NOT NULL,   -- strictly above vanilla 26.3 ceiling (e.g. >= 65536 for block_state)
    retired       INTEGER NOT NULL DEFAULT 0,
    alias_target  TEXT,               -- optional redirect if a key is ever renamed
    PRIMARY KEY (kind, key),
    UNIQUE (kind, numeric_id)
);
```

### 2.2 Lifecycle Rules
1. **Strict Append-Only Allocation:** When a Chronicle opens on a newer version of Guildmark that defines new blocks/items/entities, `guildmark-server` checks each compiled definition's canonical `key` against `registry_id_map`. Existing keys keep their exact `numeric_id`; brand-new keys are assigned `MAX(numeric_id) + 1` in a single atomic transaction.
2. **Renamed Keys (Aliases):** If a key is ever renamed in code, declare a static alias `("guildmark:old_key" -> "guildmark:new_key")` in `guildmark-protocol`. On load, the world transparently binds `old_key`'s saved `numeric_id` to `new_key` (or migrates it safely).
3. **Removed Keys (Tombstones):** Never reuse a deleted `numeric_id`. Mark `retired = 1`; any chunk referencing a retired block state renders safely as a non-crashing `guildmark:unknown_placeholder` block rather than panicking or corrupting neighboring palettes.
4. **Chunk Storage (`Pump` v2):** Custom block states stored in `Pump` v2 chunk palettes reference either their canonical string key in the section palette header or the world-pinned `numeric_id` anchored by `registry_id_map` (with `registry_hash` verified at load).
5. **Login Synchronization (`guildmark:registry_sync`):** Immediately after `guildmark:hello`, PunyPumpkin sends the Chronicle's compact `(kind, key -> numeric_id)` table + `registry_hash` to PunyHorizon. PunyHorizon builds an O(1) dense lookup table (`wire_id -> ClientDefHandle`) for the session. Even if host and guest have different local save histories, every packet in the Co-Op session speaks the host Chronicle's exact persistent IDs.

---

## 3. Client Rendering, Animation & RPG UI Pipeline (`guildmark-client`)

All Guildmark client features run natively inside PunyHorizon (`wgpu` / Vulkan + `horizon-client` UI/input stack) — zero Java/Swing/OpenGL compatibility layers.

### 3.1 Keyframe Skeletal Animation Player (`480` Clips)
- **Input:** Parses Guildmark's existing JSON animation clips (`assets/guildmark/animations/<family>/*.json`) directly into flat, cache-friendly Rust keyframe tracks (`Vec<ChannelTrack>` with bone/part ID, timestamps, cubic/linear rot/pos/scale curves, and sound/particle cue timestamps).
- **First-Person Combat (`first_person/`):** Drives crisp weapon swings, heavy charges, parries, ripostes, Flask drinking, and spell casting directly in PunyHorizon's first-person hand renderer.
- **Entities, Bosses & Ships (`fallen_warden/`, `dusk_rider/`, `hill_troll/`, `hollow_soldier/`, `dragon/`, `townsfolk/`, `companion/`, `ship/`, `sea/`):** Evaluates pose blending (idle -> walk -> windup -> strike -> stagger -> death) per rendered entity on CPU/SIMD before uploading bone/part transforms to PunyHorizon's entity renderer.

### 3.2 Dark-Iron & Burnished-Gold In-Game UI Kit
- Shared widget primitives inside `guildmark-client::ui`: iron-framed panels, burnished gold borders, carved serif headers, parchment scroll regions, custom tooltips, and Guildmark UI SFX (`assets/guildmark/sounds/ui/`).
- **Controller Compatibility Rule (from PunyHorizon `AGENTS.md`):** Every clickable/focusable RPG screen widget **must** register with PunyHorizon's input/focus helpers (`ui::button` / registered screen rects) so gamepad & crosshair focus work seamlessly across the entire screen.
- **Core In-Game Screens & HUD:**
  1. **RPG HUD Overlay:** Clean minimal bars (Health, Stamina, Posture/Poise break meter, Wardfire Flask counter, compass ribbon, active quest objective pin, Region entry calligraphic banner, Boss health/posture bar).
  2. **Watercolour Parchment World Map (`M`):** Renders continental geography directly from shared `RtfWorld` + `guildmark-world` biome/ink tables (`RegionKind::ink` RGB), overlaid with server-synced fog-of-war, discovered Villages/Capitals/Wardfires/Lairs, roads, active caravans, Era V Wonders, and Co-Op party icons.
  3. **Over-the-Shoulder Voiced Dialogue UI:** Smooth camera rail framing the speaking Townsfolk/Companion/Quest-Giver, playing their exact Kokoro/ElevenLabs `.ogg` voice line (`assets/guildmark/sounds/voice/`), displaying carved speaker nameplate + subtitles + branching choices + Co-Op vote indicator.
  4. **Guild Ledger, Quest Board, Settlement & Empire Screens:** Contracts, Guild Rank progression, market/trade tables, cooking/crafting stations, companion party sheet, and 5-Era Living Empire council UI.

### 3.3 Atmosphere: Regional Fog & Dynamic Orchestral Music
- **Regional Fog:** PunyHorizon's sky/fog uniform smoothly interpolates (`~2.5 s` exponential blend) toward the current `RegionKind`'s `fog_color`, `fog_tint`, and `fog_end` values (from Doc `02` §3), integrated cleanly with PunyHorizon's HDR pipeline (`docs/hdr-passes.md` — no post-pass breaks).
- **Dynamic Music Controller:** Crossfades smoothly (`~3.0 s` equal-power fade) between:
  - Region exploration themes (`guildmark:music.region.<id>`),
  - Combat / Boss / Dusk Rider / Siege intensity tracks (`guildmark:music.*`),
  - Tavern / Capital / Festival ambience,
  - Silent breathing intervals so music feels evocative rather than exhausting.
