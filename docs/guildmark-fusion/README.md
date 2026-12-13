<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/README.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# Guildmark Fusion — AI Agent Architecture Hub

**Guildmark Fusion** combines **PunyPumpkin** (high-throughput Rust Minecraft 26.3 server), **PunyHorizon** (Vulkan Rust client + GPUI launcher), and **Guildmark** (RPG gameplay specification + 241 MB asset library) into a single **Solo & Co-Op RPG** platform launched from the RPG-stylized **Guildmark Launcher**.

> **Hard Scope Rule:** Solo & Co-Op RPG **only**. No MMO, no official central servers, no vanilla-client fallback, no Java mod loaders, no Bedrock.

---

## Fast Routing Index (Start Here)

Pick the document that matches your task before reading code or writing plans:

| If your task involves... | Read First |
|---|---|
| Product vision, Solo & Co-Op scope, Survival vs. RPG boundaries, what to strip | [00-VISION-AND-BOUNDARIES.md](00-VISION-AND-BOUNDARIES.md) |
| Repo/crate topology, Git-pinned shared crates, sidecar PunyPumpkin, Co-Op rules, persistence & crash recovery, `guildmark:*` protocol | [01-SYSTEM-ARCHITECTURE.md](01-SYSTEM-ARCHITECTURE.md) |
| ReTerraForged 0.0.36 terrain, versioned worldgen, 14 `RegionKind`s, progression rings, site flattening, far-LOD Capital/Wonder silhouettes | [02-TERRAIN-AND-LOD-REWRITE.md](02-TERRAIN-AND-LOD-REWRITE.md) |
| Forking `horizon/launcher/` (`gpui-fast`), dark-iron & gold UI/audio, bloat stripping, parallel `<1.5s` boot & TTI benchmarks | [03-GUILDMARK-LAUNCHER-AND-INSTANT-BOOT.md](03-GUILDMARK-LAUNCHER-AND-INSTANT-BOOT.md) |
| Zero-conversion asset loading (`6,668` OGGs, `1,098` PNGs, `480` anims), persistent namespaced registries, client HUD/Map/Dialogue/Fog | [04-ASSETS-RENDERING-AND-UI-PIPELINE.md](04-ASSETS-RENDERING-AND-UI-PIPELINE.md) |
| Phase A -> D6 vertical-slice roadmap, Kotlin package-to-crate map (all 53 packages), Definition of Done per slice | [05-PORTING-ROADMAP-AND-SLICES.md](05-PORTING-ROADMAP-AND-SLICES.md) |
| Build/test/E2E commands (`-p horizon-game` rule!), Cargo `[patch]` local dev, doc sync manifest, TTI benchmarks, git/remote policy | [06-AGENT-PLAYBOOK-AND-VERIFICATION.md](06-AGENT-PLAYBOOK-AND-VERIFICATION.md) |

---

## Repository & Ownership Map

| Role | Local Path | Git Remote (Push Target) | Primary Branch | Responsibility |
|---|---|---|---|---|
| **PunyPumpkin** (Canonical Docs Host & Server) | `/home/ransom/.t3/worktrees/Pumpkin/t3-2eef95f6-812ba19077fe7fda` *(or user's Pumpkin checkout)* | `fork` (`https://github.com/Vaspyyy/Pumpkin.git`) — **NEVER `origin`** | `t3/comprehensive-profiler-overhaul` | MC 26.3 server runtime, `Pump` v2 chunks, Starlight, Alternate Current, sidecar hosting, server integration of `guildmark-server` & terrain engine |
| **PunyHorizon** (Client & Launcher) | `/home/ransom/Projekte/horizon` | `fork` (`https://github.com/Vaspyyy/horizon-fork.git`) — **NEVER `origin`** | `feat/punypumpkin-continental-lod` | Vulkan MC 26.3 client (`horizon-game`), 256-512 chunk far-LODs, `horizon-friends` Co-Op tunnel, forked `guildmark-launcher` (`gpui-fast`), client integration of `guildmark-client` & `guildmark-assets` |
| **Guildmark** (Frozen Oracle & Asset Source) | `/home/ransom/Projekte/Guildmark` | `origin` (`https://github.com/Vaspyyy/Guildmark.git`) | `main` | Frozen 342k LOC Kotlin/NeoForge 26.3 gameplay/balance oracle + authoritative 241 MB raw assets (`src/main/resources/{assets,data}/guildmark/`) |
| **Guildmark Rust Workspace** *(Canonical Shared Crates)* | `/home/ransom/Projekte/guildmark-rust` | `origin` (`https://github.com/Vaspyyy/guildmark-rust.git`) | `main` | Canonical Git-pinned source for `pumpkin-reterraforged`, `guildmark-world`, `guildmark-protocol`, `guildmark-assets`, `guildmark-server`, and `guildmark-client` |

---

## Seven Non-Negotiable Engineering Invariants

Every agent working in any repository must enforce these seven contracts:

1. **Canonical Git-Pinned Shared Crates:** Shared crates (`guildmark-*`, and `pumpkin-reterraforged` once migrated) have **one canonical source** pinned by exact Git `rev` in both `PunyPumpkin` and `PunyHorizon`. Never drift via hand-copied folders; use Cargo `[patch]` overrides during simultaneous local edits and verify matching `Cargo.lock` revisions before committing.
2. **Manifest-Verified Documentation:** `docs/guildmark-fusion/` is edited **only** in PunyPumpkin, then hashed and mirrored via `python3 tools/sync_guildmark_docs.py --update-manifest --sync`. Every mirror carries [MANIFEST.json](MANIFEST.json) with SHA-256 digests and `doc_version`. Run `--check` before trusting or shipping doc changes.
3. **Versioned Persistence & Cross-Store Crash Recovery:** Every Chronicle stores RPG state in `<world>/guildmark/chronicle.sqlite` (WAL mode, sequential forward-only `schema_migrations`, pre-migration backups) coordinated with `Pump` v2 chunks via a checkpoint epoch and write-ahead `pending_block_mutations` journal.
4. **Versioned Worldgen Determinism:** Every Chronicle permanently pins `worldgen_version` + an immutable terrain preset snapshot at creation. Engine terrain upgrades introduce a new `WorldgenVersion` variant — they **never** silently alter terrain, rivers, or landmark footprints in existing Chronicles.
5. **Persistent Namespaced Registries:** Custom blocks, items, entities, and regions are keyed by immutable `guildmark:<name>` strings mapped to append-only per-world numeric IDs (`registry_id_map`), synced at login via `guildmark:registry_sync`. Adding or retiring content never shifts IDs or corrupts saves.
6. **Explicit Solo & Co-Op Authority:** Solo and Co-Op both run over a supervised local `127.0.0.1` PunyPumpkin sidecar. Host server is sole gameplay authority; player identity uses persistent UUIDs; world-scoped progression (regions, Wardfires, settlements, story, Empire) and player-scoped state (inventory, rank, instanced boss loot) follow strict ownership rules.
7. **Real Interactivity Benchmarks (TTI):** Startup performance is tracked separately for **Warm Start**, **Cold Start**, and **New Chronicle Creation**, measuring true **Time-To-Interactive** (frame presented + spawn physics ready + RPG bootstrap applied + live input round-trip acknowledged), never just first Vulkan swapchain present.

---

## Current Phase Status

| Phase | Scope | Status |
|---|---|---|
| **Baseline** | Pure-Rust ReTerraForged 0.0.36 (1,024-tall Overworld) live in PunyPumpkin + PunyHorizon 256-chunk Vulkan LODs (`continental_lod` v2) | **Complete** |
| **Docs & Spec** | Canonical `docs/guildmark-fusion/` + `MANIFEST.json` + automated sync script + `AGENTS.md` across all 3 repos | **Complete** |
| **Phase A** | Canonical Git-pinned `Vaspyyy/guildmark-rust`, `WorldgenVersion` V1/V2 pinning, 14 `RegionKind`s, Progression Rings, Capital/Village/Road/Wardfire/Wonder flattening, `continental_lod` v3 silhouettes, regional terrain features | **Complete** |
| **Phase B** | Forked `guildmark-launcher` (`gpui-fast`), dark-iron/gold raster UI + Guildmark OGG audio, sidecar PunyPumpkin supervisor (`--bind 127.0.0.1:0`, `--parent-pid` watchdog), `1.01s` Warm / `1.73s` Cold / `1.39s` New Chronicle TTI, 1-click `horizon-friends` encrypted Co-Op | **Complete** |
| **Phase C** | `guildmark-protocol` (10 channels, `hello`/`registry_sync`/`bootstrap`/`audio_atmo`/`session`), zero-conversion `guildmark-assets` (`6,668` OGGs / `1,098` PNGs / `480` anims / `376` data files), crash-safe `chronicle.sqlite` (WAL, `V0001` migrations, 339-entry append-only `registry_id_map`, 2PC `pending_block_mutations` recovery, barrier checkpoints), smooth `2.5s` regional fog tint, `3.0s` equal-power orchestral music crossfader, dark-iron/gold RPG HUD & calligraphic Region Entry Banner (`1.01s` Warm / `1.97s` Cold TTI) | **Complete** |
| **Slice D1** | Server-authoritative Action Combat (`guildmark:combat`, 7 weapon classes / 57 moves, stamina/focus/poise economy, dodge roll/backstep i-frames, timed 6-tick parry & guard-break, enemy stance breaks + 2.5× Ripostes/Backstabs), world-wide Wardfires (`V0002__slice_d1` SQLite migration with `pre-migration-v1.sqlite` backups, starter shrine, 48-block foe reset), personal Warden's Flask (tick-15 heal, refill on rest/respawn), Death Purses (hazard safe-ground fallback, walk-back recovery, forfeit-on-second-death), hostile-prioritized Lock-On (`G`), dark-iron/gold Combat HUD & real Guildmark `.ogg` combat cues (`1.35s` Warm / `2.29s` Cold / `1.81s` New Chronicle TTI; 7-stage Solo & 2-Player Co-Op Vulkan E2E verified; `guildmark-rust` `@ cbb162fb542c`) | **Complete** |
| **Slices D2–D6** | **Full Guildmark Fusion Complete (`v2.0.0`)** — All 53 Kotlin packages ported & live-wired across PunyPumpkin + PunyHorizon (`guildmark-rust` `@ e2b434c0c271`, `V0001 -> V0007` SQLite migrations + `checkpoint-last-good.sqlite`, all 10 `guildmark:*` channels + `continental_lod` v3): **D2** Co-Op Contracts (`quest_pool/`), Ranks/XP, Relics & Watercolour Parchment World Map (`M`); **D3** 300-village off-screen living world (`<0.01 ms/tick`), materialized Villages, voiced Townsfolk Dialogue (`O`, real `.ogg` cues + Co-Op party vote), Markets & Coach fast-travel; **D4** Walled Capitals (seamless LOD -> voxel), Field Bosses (2P Co-Op HP scaling `x1.45`, Boss Bar, instanced per-player loot `F`) & Hollow Crown Story; **D5** Multi-crew Sailing Ships (`J`, `105+` chunks Outer Sea Co-Op zero-desync), Tier 3 islands, Campfire Cooking (`U`) buffs, Seasons & Abyss; **D6** 5-Era Living Empire (`K`), Realm Charters & Era-V World-Wonders (`pending_block_mutations` 2PC + live `built_wonders_mask` `continental_lod` v3 broadcast visible `180` chunks away on the 256-chunk Vulkan horizon). Verified via Solo + 2-Player Co-Op live Vulkan E2E + 8 inspected 1280×720 screenshots, `clippy` 0 warnings, `check_public_tree.py` PASS, 2-Client Encrypted Co-Op PASS (`2.44s`), Watchdog PASS (`471 ms`), and 3-Tier TTI (`2.59s` Cold / `2.28s` New Chronicle PASS; `1.66s` Warm prewarmed under `7.9/16`-core concurrent host load with `11.0 ms` total D1–D6 login sync delta proving zero startup regression) | **Complete (`v2.0.0`)** |
