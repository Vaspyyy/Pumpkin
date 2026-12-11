<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/00-VISION-AND-BOUNDARIES.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 00 — Vision, Scope & Architectural Boundaries

## 1. North Star: "The Morning Test"

A player opens the **Guildmark Launcher** before coffee:
1. Within a fraction of a second, a **dark-iron and burnished-gold** desktop launcher appears over an animated continental vista with Guildmark's orchestral title theme softly playing.
2. Three bold actions sit front and center: **`CONTINUE`**, **`NEW CHRONICLE`**, and **`CO-OP / HOST`**.
3. Clicking **`CONTINUE`** drops the player directly into their living, 1,024-block-tall, 256-chunk-horizon Guildmark world — **interactive and responsive in under 1.5 seconds (warm start)**, skipping the Minecraft title screen, server list, and Java loading bars entirely.
4. Standing on a ridgeline above a Heartland river valley, the player sees real far-horizon silhouettes of a walled Capital and distant mountains, hears the Heartland music swelling into Wildwood haze as they ride out, fights a Dusk Rider with crisp first-person weapon animations and posture parries, and clicks one button in the pause menu to copy an encrypted Co-Op invite code so a friend joins the exact same Chronicle seamlessly.

Guildmark is **the RPG**; PunyPumpkin and PunyHorizon are **its native Rust engine**.

---

## 2. Locked Scope: Solo & Co-Op RPG Only

This project is explicitly scoped as a **Solo & Co-Op RPG** (1 to ~8 players per Chronicle, hosted locally by one player). **MMO scope is permanently dropped.**

### Explicit Non-Goals (Never Build These)

| Non-Goal | Why Excluded |
|---|---|
| **MMO sharding / dedicated central servers / realm clusters** | Adds massive distributed-state complexity with zero benefit for Solo & Co-Op Chronicles. |
| **Official server browser, partner tabs, cosmetics shop, telemetry** | Bloat inherited from public launcher distributions; strip from Guildmark Launcher. |
| **Vanilla Minecraft client compatibility on Guildmark worlds** | Requiring vanilla clients forces ugly NBT/resource-pack hacks instead of native Vulkan rendering, custom animations, and custom UI screens. PunyHorizon is the required client. |
| **Java Edition mod loaders (Fabric / NeoForge / Forge) & modpack browsers** | Everything players run is compiled Rust. No JVM, no mixin patching, no CurseForge/Modrinth browser inside Guildmark Launcher. |
| **Bedrock Edition protocol / Geyser / WebRTC** | Already stripped in PunyPumpkin (`crates/pumpkin-core/src/net/bedrock/mod.rs` is a stub); keep stripped. |
| **Upstream PR parity constraints** | Both PunyPumpkin and PunyHorizon are personal forks (`Vaspyyy/Pumpkin`, `Vaspyyy/horizon-fork`). Upstream scope restrictions do not apply when a cleaner, faster, RPG-native design exists. Never open PRs autonomously. |

---

## 3. Survival Minecraft vs. Guildmark RPG Boundary

Guildmark Fusion is **RPG-first over full Survival Minecraft**. Players still get the tactile freedom of voxel survival, while Guildmark owns progression, combat, living settlements, and atmosphere by default.

| Subsystem | Owner | Rule for Agents |
|---|---|---|
| **Mining, placing, building, physics, fluids, lighting, redstone, farming** | **Vanilla MC 26.3** (PunyPumpkin + PunyHorizon) | Keep 100% functional and fast (Starlight lighting, Alternate Current redstone, full survival block catalog, Nether & End dimensions intact). |
| **Vanilla crafting & smelting** | **Hybrid** | Vanilla survival recipes work; Guildmark adds RPG weapons, armor, cooking, potions/flasks, masonry, and workshop recipes (`data/guildmark/recipe/`). |
| **Combat (melee, parry, stamina, posture, poise, spells, hitboxes, death/Wardfires)** | **Guildmark** | Replaces vanilla click-spam combat by default. Wardfires replace naive bed-respawn loops; death drops/recovery follow Guildmark's Flask & Wardfire rules. |
| **Overworld Terrain, Climate & Far-LODs** | **Guildmark-aware `pumpkin-reterraforged` + `guildmark-world`** | 1,024-tall continents, branching rivers, hydraulic erosion, 14 `RegionKind`s, radial progression rings, deterministic landmark flattening, and 256-512 chunk far-LODs. |
| **Overworld Settlements, Roads, Economy & NPCs** | **Guildmark** | Replaces vanilla villages/pillager outposts/wandering traders with Guildmark's living Villages, 64x64 chunk walled Capitals, Roads, Caravans, Townsfolk dialogue, Markets, Sieges, and 5-Era Living Empire. |
| **Progression, Quests, Factions, Bosses & Story** | **Guildmark** | Replaces vanilla advancement grind with Guild Ranks, Quest Boards, Contracts, Relics, Lairs, Field Bosses, Dusk Riders, Dragons, Named Companions, and the Hollow Crown storyline. |
| **Atmosphere (Fog, Region Music, Voice Acting, UI Chrome)** | **Guildmark** | Regional fog color/tint/end distance, 20 orchestral music tracks, 5,481+ voiced NPC lines, watercolour parchment World Map (`M`), and dark-iron/gold RPG UI. |

---

## 4. Relationship to the Frozen Kotlin Guildmark Repo

`/home/ransom/Projekte/Guildmark` contains **1,300 Kotlin files (~342k LOC)** across **53 top-level packages** targeting NeoForge 26.3, plus **241 MB** of handcrafted/generated audio, textures, animations, and gameplay JSON data.

Agents must treat that repository under two strict rules:

1. **Frozen Gameplay, Balance & Narrative Oracle:**
   - Do **not** add new features to the Kotlin codebase unless the user explicitly asks.
   - When porting a subsystem to Rust, read the corresponding Kotlin package (`src/main/kotlin/io/github/vaspyyy/guildmark/<pkg>/`) to extract exact game rules, balance numbers, state machines, quest formulas, dialogue trees, and edge cases.
   - **Port the design, not NeoForge boilerplate:** Replace `SavedData` / `AttachmentType` with `chronicle.sqlite` tables; replace 294 fine-grained NeoForge `CustomPacketPayload` classes with cohesive binary Rust channel structs; replace Java tick listeners with PunyPumpkin's tick/island/async architecture.
2. **Zero-Conversion Asset & Data Source:**
   - Never recreate art, voice lines, music, or animation clips that already exist in `/home/ransom/Projekte/Guildmark/src/main/resources/`.
   - PunyHorizon (`guildmark-assets`) directly loads Guildmark's `6,668` `.ogg` files, `1,098` `.png` textures, `480` animation JSONs, fonts, lang JSONs, and gameplay data JSONs with zero manual conversion.

---

## 5. Hardware & Performance Philosophy

- **Target Hardware:** 16 logical CPUs (AMD Zen with `avx2`, `fma`, `aes`, `vaes`), **64 GB DDR4 RAM**, modern Vulkan GPU.
- **Trade RAM for Speed:** Generously cache decoded textures, animation clips, chunk packets, eroded terrain tiles, and SQLite page caches in RAM.
- **No Loading-Screen Culture:** Every architectural choice — sidecar PunyPumpkin (`~15 ms` boot), `Pump` v2 binary chunks, `libdeflate`, `gpui-fast` launcher, cached Vulkan pipelines, pre-warmed local server — exists so launching and playing feels instantaneous.
