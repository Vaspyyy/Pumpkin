<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/05-PORTING-ROADMAP-AND-SLICES.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 05 — Vertical-Slice Porting Roadmap (Phases A -> D6)

Guildmark Fusion is built as **playable vertical slices** — every phase delivers a visibly runnable, E2E-verified improvement in PunyPumpkin + PunyHorizon rather than months of disconnected scaffolding.

```mermaid
flowchart LR
    A["Phase A\nVersioned Terrain,\nRings & LOD Silhouettes"]
    B["Phase B\nGuildmark Launcher,\nSidecar Boot & Co-Op"]
    C["Phase C\nProtocol, Persistent IDs,\n241MB Assets & SQLite"]
    D1["D1: Action Combat,\nWardfires & HUD"]
    D2["D2: Guild Contracts,\nRanks & World Map"]
    D3["D3: Living Villages,\nTownsfolk & Roads"]
    D4["D4: Capitals, Bosses\n& Hollow Crown Story"]
    D5["D5: Ships, Sea,\nCooking & Abyss"]
    D6["D6: 5-Era Living\nEmpire & Wonders"]

    A --> B --> C --> D1 --> D2 --> D3 --> D4 --> D5 --> D6
```

---

## Phase A — Guildmark Terrain, Versioned Determinism & Far-LOD Silhouettes

- **Goal:** Upgrade the existing ReTerraForged 0.0.36 baseline into a canonical Git-pinned, versioned Guildmark terrain & far-LOD engine.
- **Owned Crates/Files:**
  - Canonical shared workspace (`guildmark-rust`): migrate `pumpkin-reterraforged` (adding `WorldgenVersion::V1` frozen baseline + `WorldgenVersion::V2` Guildmark engine) and create `guildmark-world`.
  - `PunyPumpkin`: pin canonical Git `rev`, upgrade `continental.rs` & `punypumpkin:continental_lod` to **v3**, persist `worldgen_version` in world metadata.
  - `PunyHorizon`: pin matching canonical Git `rev`, remove manual vendored copy of `pumpkin-reterraforged`, upgrade `punypumpkin_lod.rs` to consume `v3` and render Capital & Wonder silhouettes on the 256-chunk horizon.
- **Kotlin Reference:** `region/RegionKind.kt`, `region/terrain/RegionTerrain.kt`, `city/CapitalPlacement.kt`, `docs/empire-vision.md`.
- **Definition of Done:**
  1. `WorldgenVersion::V1` golden vector tests pass identically to baseline (`(-48, -48) == 82` + 64-point vector file).
  2. `WorldgenVersion::V2` generates a guaranteed dry Tier 1 `HEARTLAND`/`WILDWOOD` origin continent, smooth warped Tier 2 (`1,500+`) and Tier 3 (`3,000+`) rings, flattened Capital/Village/Road/Wardfire sites, and deterministic 14 `RegionKind`s.
  3. Live Vulkan 256-chunk E2E confirms zero cliff seams between `ServerTerrain` and `ContinentalLodSource`, plus visible Capital curtain-wall silhouettes on the horizon.
  4. `Cargo.lock` in both PunyPumpkin and PunyHorizon resolves the exact same Git `rev` of `pumpkin-reterraforged` and `guildmark-world`.

---

## Phase B — Guildmark Launcher, `<1.5s` Sidecar Boot & 1-Click Co-Op

- **Goal:** Ship the dark-iron & gold **Guildmark Launcher** (`gpui-fast`) with 1-click `CONTINUE` / `NEW CHRONICLE` / `CO-OP / HOST`, supervised sidecar PunyPumpkin, and 3-tier TTI benchmarks.
- **Owned Crates/Files:**
  - `PunyHorizon`: fork `launcher/` into `guildmark-launcher/` (reskinned `gpui-fast` app, stripped modpack/wardrobe/shop/servers/telemetry bloat, Guildmark scenery & title music, `chronicle.toml` manager, sidecar PunyPumpkin supervisor, `horizon-friends` 1-click Co-Op modal).
  - `PunyPumpkin`: `--bind 127.0.0.1:0`, machine-readable `READY` stdout line, `--local-token` loopback fast-auth, `--parent-pid` watchdog clean shutdown, Solo pause support (`guildmark:session`).
- **Definition of Done:**
  1. Clicking **`CONTINUE`** spawns sidecar PunyPumpkin + PunyHorizon (`--quickPlayMultiplayer`) with zero MC title screen and clean process cleanup on exit/kill.
  2. Clicking **"Open Chronicle to Friends"** produces a valid `friend:<code>` invite code that a second PunyHorizon instance connects to over loopback/LAN/Tailscale with zero server restart.
  3. Automated 3-tier TTI benchmark suite passes: **Warm Start `< 1,500 ms`**, **Cold Start `< 3,500 ms`**, **New Chronicle `< 2,500 ms`** measured to real player interactivity (`input_ack_rtt_done`).

---

## Phase C — Shared Protocol, Persistent Registries, Zero-Conversion Assets & World DB

- **Goal:** Build the vertical-slice RPG foundation connecting PunyPumpkin and PunyHorizon with Guildmark's real 241 MB assets, persistent IDs, and crash-safe SQLite saves.
- **Owned Crates/Files:**
  - `guildmark-protocol`: `guildmark:*` channel framing (`hello`, `registry_sync`, `bootstrap`, `audio_atmo`, `session`).
  - `guildmark-assets`: indexed zero-conversion loader for `assets/guildmark/` (`6,668` OGGs, `1,098` PNGs, `480` anim JSONs, fonts, lang) and `data/guildmark/`.
  - `guildmark-server`: `<world>/guildmark/chronicle.sqlite` (WAL, `schema_migrations`, pre-migration backups, `registry_id_map`, `pending_block_mutations` crash-recovery journal, Barrier Checkpoints) + regional terrain block generation (`bog_rot`, `ash`, `icicle`, `glimmer_crystal`, etc.).
  - `guildmark-client`: dark-iron/gold UI kit primitives, Region entry calligraphic banner, dynamic `RegionKind` fog & orchestral music crossfade, minimal HUD frame.
- **Definition of Done:**
  1. Adding a new dummy block/item to the registry and reopening an existing Chronicle appends `max_id + 1` with zero corruption; retiring an ID renders safely as placeholder.
  2. Simulated `SIGKILL` mid-structure-placement recovers cleanly on restart by replaying `pending_block_mutations`.
  3. Player walks from `HEARTLAND` into `WILDWOOD` and `MARSH`: regional blocks (`bog_rot`, `bog_lantern`, `cattails`) appear with real Guildmark HD textures, fog smoothly tints to `0x5F6B3C`, banner fades in, and `music.region.marsh` crossfades in live Vulkan E2E.

---

## Phase D — Iterative RPG & 5-Era Living Empire Ports (All 53 Kotlin Packages)

Every one of the **53 top-level packages** in `/home/ransom/Projekte/Guildmark/src/main/kotlin/io/github/vaspyyy/guildmark/` is explicitly mapped to a slice below so nothing gets orphaned:

### Slice D1 — Core Action Combat, Wardfires, Flasks & First-Person Animations *(Complete — `v1.4.0`)*
- **Kotlin Packages (`8`):** `combat`, `death`, `wardfire`, `magic`, `item`, `block`, `progression`, `advance` *(+ `registry`, `network`, `client` combat/HUD subsets)*.
- **Deliverables:** Melee combo/heavy attacks, directional parry & posture/poise breaks, stamina economy, spell casting, Wardfire placement/lighting/resting/fast-travel, refilling Flasks, death recovery rules, custom weapons/armor/items, `first_person/` & `player/` animation clips, RPG HUD bars.
- **DoD:** Solo & 2-player Co-Op combat E2E passes (server-authoritative parry/stamina/damage, Wardfire lit world-wide, personal respawn & Flask refill). *(Verified via 7-stage live Vulkan Solo + 2-Player Co-Op E2E, `V0002__slice_d1` SQLite migration + pre-migration backup tests, and `1.35s` Warm / `2.29s` Cold / `1.81s` New Chronicle TTI benchmarks.)*

### Slice D2 — Guild Contracts, Ranks, Exploration, Relics & Watercolour World Map
- **Kotlin Packages (`8`):** `guild`, `quest`, `atlas`, `region`, `loot`, `tales`, `lamps`, `ambience`.
- **Deliverables:** Guild Ranks & XP, Quest Boards, procedural Contracts from `data/guildmark/quest_pool/`, Ledger UI, Relics & loot modifiers (`data/guildmark/loot_modifiers/`), Region discovery & naming, watercolour parchment World Map (`M`) with fog-of-war & pins, ambient lanterns/sounds.
- **DoD:** Accepting a contract in Co-Op shares kill progress across party members within 128 blocks and pays out per-player rewards; discovering a new Region reveals it on the shared Chronicle parchment map.

### Slice D3 — Off-Screen Living World, Villages, Townsfolk, Roads, Economy & Sieges
- **Kotlin Packages (`12`):** `village`, `townsfolk`, `road`, `cart`, `caravan`, `economy`, `trade`, `mill`, `industry`, `homestead`, `festival`, `siege`.
- **Deliverables:** High-speed off-screen settlement/market/caravan simulator (`<0.05 ms/tick` for 300+ villages persisted in `chronicle.sqlite`), materializing procedural Villages & Townsfolk on chunk load, over-the-shoulder voiced NPC dialogue (5,481+ `.ogg` lines + Co-Op observe/vote), road networks & fast-travel coaches/carts, local markets & trade sets, mills/industry/homesteads, seasonal festivals, and village raids/sieges.
- **DoD:** 300-village stress benchmark holds `<0.1 ms/tick`; walking into a materialized village plays voiced Townsfolk dialogue and lets players trade and ride a coach along a flattened road.

### Slice D4 — Walled Capitals, Lairs, Field Bosses, Outlaws, Companions & Hollow Crown Story
- **Kotlin Packages (`10`):** `city`, `lair`, `enemy`, `field`, `outlaw`, `dragon`, `companion`, `party`, `story`, `faction`.
- **Deliverables:** 64x64 chunk procedural walled Capitals matching Phase A flattened sites & far-LOD silhouettes, multi-room Lairs & Dungeons, custom animated enemies & bosses (`fallen_warden`, `hollow_soldier`, `hill_troll`, `dusk_rider`, `renegade`, `dragon`) with Co-Op HP scaling and instanced per-player loot, Faction standings, Named Companions & Party management, and the full Hollow Crown main story arc.
- **DoD:** Riding from 150 chunks out toward a Capital transitions seamlessly from LOD silhouette to walkable walled city; defeating a Field Boss in 2-player Co-Op drops independent instanced loot for each player and advances shared story flags.

### Slice D5 — Sailing Ships, Outer Sea Archipelagos, Cooking, Seasons & Deep Abyss
- **Kotlin Packages (`8`):** `ship`, `sea`, `island`, `vehicle`, `cooking`, `season`, `abyss`, `aether`.
- **Deliverables:** Constructible & sailable ships (`ship/` & `sea/` animations, multi-player crew boarding), Tier 3 Outer Sea archipelagos & uncharted islands, horse/draught vehicles (`draught_horse/`), campfires & cooking (`data/guildmark/cook_roles/`), world seasons affecting visuals/festivals/crops, and late-game Deep Abyss / Aether encounters.
- **DoD:** Two players board one ship from a Capital harbour, sail across 100+ chunks of Outer Sea into a Tier 3 island with zero desync, and cook buffs at a camp.

### Slice D6 — 5-Era Living Empire Expansion & Horizon World-Wonders
- **Kotlin Packages (`3`) + Design Docs:** `empire`, `war`, `wonder` + `/home/ransom/Projekte/Guildmark/docs/empire-vision.md` & `empire-slice1-design.md`.
- **Deliverables:** Slices 1–6 of the Living Empire expansion — Founding a Realm Charter, Vassal Settlements, Dynasties & Councils, Territorial Wars & Grand Sieges, and multi-stage **Era V World-Wonders** whose completion flips `built_wonders_mask` in `continental_lod` v3 so finished monuments tower over the 256-chunk Vulkan horizon.
- **DoD:** Completing a World-Wonder persists via `pending_block_mutations`, updates `built_wonders_mask`, and immediately renders on the far horizon from 180 chunks away in Vulkan E2E.

*(Note: The `49` gameplay packages above plus the `4` shared infrastructure packages — `registry`, `network`, `client`, `entity`, alongside root bootstrap files `Guildmark.kt` & `GuildmarkConfig.kt` — account for all `53` top-level Kotlin packages.)*
