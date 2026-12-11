<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/01-SYSTEM-ARCHITECTURE.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 01 — System Architecture, Persistence, Co-Op & Wire Protocol

## 1. Hybrid Workspace & Canonical Shared-Crate Topology

Engine mechanics live directly inside **PunyPumpkin** and **PunyHorizon**, while all Guildmark RPG rules, world-landmark math, binary wire codecs, and asset loaders live in a **single canonical shared Rust workspace** (`guildmark-rust`) pinned by exact Git revision.

```mermaid
flowchart TD
    subgraph Canonical["Canonical Shared Rust Workspace (Single Git Source, Pinned by rev)"]
        RTF["pumpkin-reterraforged (Versioned ReTerraForged 0.0.36)"]
        GMW["guildmark-world (14 RegionKinds, Progression Rings, Landmark Flattening, LOD Silhouettes)"]
        GMP["guildmark-protocol (guildmark:* Binary Frames, Registry Sync, Co-Op Messages)"]
        GMA["guildmark-assets (Zero-Conversion Loader: OGG, PNG, 480 Anims, Data JSONs)"]
        GMS["guildmark-server (Authoritative RPG Simulation, SQLite Persistence, Off-Screen World)"]
        GMC["guildmark-client (RPG HUD, Iron/Gold UI, Parchment Map, Anim Player, Fog & Audio)"]
    end

    subgraph ServerRepo["PunyPumpkin (Vaspyyy/Pumpkin)"]
        PK["pumpkin / pumpkin-core / pumpkin-world"]
    end

    subgraph ClientRepo["PunyHorizon (Vaspyyy/horizon-fork)"]
        HC["horizon-game / horizon-client"]
        GL["guildmark-launcher (Forked horizon/launcher gpui-fast)"]
    end

    GMW --> RTF
    GMS --> GMW
    GMS --> GMP
    GMS --> GMA
    GMC --> GMW
    GMC --> GMP
    GMC --> GMA

    PK --> RTF
    PK --> GMS
    HC --> RTF
    HC --> GMC
    GL --> GMA
    GL -->|"Spawns & Supervises"| PK
    GL -->|"Launches --quickPlayMultiplayer"| HC
```

### Canonical Git Revision Pinning (Replacing Manual Vendoring)

> **Policy Change:** Do **not** manually maintain copy-pasted crate directories across PunyPumpkin and PunyHorizon.

1. **One Canonical Source:** Every shared crate (`guildmark-protocol`, `guildmark-world`, `guildmark-assets`, `guildmark-server`, `guildmark-client`, and `pumpkin-reterraforged` once migrated in Phase A) has **exactly one** canonical Git repository and commit history.
2. **Exact Revision Pinning in Both Consuming Repos:** Both `PunyPumpkin/Cargo.toml` and `PunyHorizon/Cargo.toml` pin shared crates by exact Git commit SHA (`git = "https://github.com/Vaspyyy/<repo>.git", rev = "<40-char-sha>"`) — never a floating branch.
3. **Zero-Friction Simultaneous Local Dev (`[patch]`):** When developing across the shared workspace and PunyPumpkin/PunyHorizon at the same time, use an **untracked local** `.cargo/config.toml` override:
   ```toml
   [patch."https://github.com/Vaspyyy/guildmark-rust.git"]
   pumpkin-reterraforged = { path = "/home/ransom/Projekte/guildmark-rust/crates/pumpkin-reterraforged" }
   guildmark-protocol    = { path = "/home/ransom/Projekte/guildmark-rust/crates/guildmark-protocol" }
   guildmark-world       = { path = "/home/ransom/Projekte/guildmark-rust/crates/guildmark-world" }
   guildmark-assets      = { path = "/home/ransom/Projekte/guildmark-rust/crates/guildmark-assets" }
   guildmark-server      = { path = "/home/ransom/Projekte/guildmark-rust/crates/guildmark-server" }
   guildmark-client      = { path = "/home/ransom/Projekte/guildmark-rust/crates/guildmark-client" }
   ```
4. **Commit-Time Parity Lock Check:** Before pushing changes that span server and client, commit & push the canonical shared workspace first, bump `rev = "<new-sha>"` in both `PunyPumpkin/Cargo.toml` and `PunyHorizon/Cargo.toml`, and verify both `Cargo.lock` files resolve the **exact same commit SHA** for every shared crate. (Protocol compatibility is also enforced at runtime via `protocol_version` + `worldgen_version` checks in `guildmark:hello`.)

---

## 2. Unified Sidecar Server Architecture (Solo = Co-Op)

There is **no separate singleplayer integrated-server engine** inside PunyHorizon for Guildmark worlds. Both Solo and Co-Op execute the exact same PunyPumpkin binary as a **supervised local sidecar** on `127.0.0.1:<ephemeral-port>`.

### Sidecar Lifecycle Contract
1. **Spawn:** Guildmark Launcher starts `pumpkin` with:
   - `--world <chronicle_dir>`
   - `--bind 127.0.0.1:0` (OS assigns an ephemeral port; PunyPumpkin prints a machine-readable `READY port=<N> worldgen_version=<V> chronicle_id=<UUID>` line on stdout/IPC pipe within ~15–40 ms)
   - `--local-token <32-byte-hex>` (one-time secret passed via stdin/env so local Solo join authenticates in `<1 ms` with zero Mojang session server round-trip while still binding the player's real persistent UUID)
   - `--parent-pid <launcher_pid>` + `run_leases` watchdog (if Launcher dies unexpectedly, PunyPumpkin runs an immediate clean barrier save and exits cleanly within 2 seconds — never leaving orphaned server processes).
2. **Solo -> Co-Op Promotion (Live, Zero Restart):**
   - While playing Solo, the host clicks **"Open Chronicle to Friends"** in the pause menu or Launcher.
   - PunyHorizon starts Horizon's existing **`horizon-friends`** encrypted host tunnel (`SPAKE2` over Ed25519 + `ChaCha20-Poly1305` + UPnP/PCP/NAT-PMP + STUN + Tailscale/LAN) pointed straight at `127.0.0.1:<sidecar-port>`.
   - PunyPumpkin switches its session policy from local-only to Co-Op (accepting authenticated guests forwarded from the host tunnel, with configurable max players default `8` and optional online-mode MS session verification when the host has an active MS token).
   - No world reload, no disconnect, no external server required.

---

## 3. Co-Op Authority, Identity, Reconnection & Progression Rules

Because Solo and Co-Op share the same server, Co-Op rules are first-class architecture — never bolted on later.

### 3.1 Player Identity
- **Online (Microsoft Account Signed In):** Canonical `player_uuid` is the player's verified Mojang/Microsoft UUID. Skins, capes, and identity persist across machines.
- **Offline / Local Dev Mode:** Launcher generates and persists a stable UUIDv4 once in `<launcher-home>/offline_identity.json` (never naively hashed solely from a mutable display name that can collide or reset on rename).
- **Host Pinning:** When a Chronicle is created, `world_meta.host_player_uuid` records the creator's UUID. Host permissions (pause-when-alone, open/close Co-Op tunnel, kick/ban guest, force backup, world difficulty/cheat toggles) bind to `host_player_uuid`.

### 3.2 Host Authority Model
- **Single Source of Truth:** The host's PunyPumpkin sidecar is **100% authoritative** for hit validation, posture/stamina/damage math, loot generation, inventory transactions, quest state transitions, NPC dialogue state, settlement simulation, economy ticks, and block/structure placement.
- **Client Prediction & Intent Messages:** PunyHorizon predicts local movement, camera, first-person swing animation starts, and UI transitions immediately for zero-lag feel, sending compact intent packets (`guildmark:combat_intent`, `guildmark:dialogue_choice`, `guildmark:quest_action`). Server reconciles authoritative health/stamina/inventory/quest deltas.
- **Singleplayer Pause Behavior:** When `connected_players == 1` and Co-Op sharing is off, opening the pause menu sends `guildmark:pause_request(true)` so PunyPumpkin pauses world/AI/combat ticks cleanly like a true singleplayer RPG. As soon as Co-Op sharing is active or `connected_players > 1`, pause menus keep the world ticking.

### 3.3 Disconnection, Reconnection & Host Shutdown
- **Guest Disconnect (Graceful or Network Drop):**
  - If out of active boss/combat aggro: guest entity despawns immediately; position, health, stamina, Flask charges, active buffs, inventory, and active contract state flush transactionally to `chronicle.sqlite`.
  - If in active combat: brief 3-second grace window prevents accidental disconnect death (or instant despawn in Co-Op with friend still holding aggro); state flushes cleanly.
  - **Auto-Reconnect:** On transient tunnel hiccup, PunyHorizon displays a non-destructive dark-iron reconnecting banner for up to `10 s` retrying the invite endpoint before returning to the Launcher. Reconnecting with the same `player_uuid` restores exact position, inventory, cooldowns, and active party/quests.
- **Host Shutdown / Crash:**
  - **Graceful Exit:** Host clicking "Save & Quit" triggers a final **Barrier Checkpoint** (flushing `Pump` v2 chunks + `chronicle.sqlite`), sends every guest a clean `Chronicle saved — host closed session` disconnect packet, tears down UPnP/NAT-PMP mappings, and stops the sidecar.
  - **Unexpected Host Crash:** Guests time out cleanly to a Launcher summary screen ("Lost connection to host"). Because the host uses atomic WAL + cross-store checkpoint recovery (§4), the Chronicle reopens intact with zero corruption.

### 3.4 World-Scoped vs. Player-Scoped State & Quest Ownership

| State Domain | Scope | Ownership & Co-Op Behavior |
|---|---|---|
| **Terrain, Chunks, Placed Blocks, Structures** | **World-Scoped** | Shared by all players; server-authoritative. |
| **Discovered Regions, Fog-of-War & Atlas Pins** | **World-Scoped (Shared Chronicle Atlas)** | Discovering a region, village, capital, or Wardfire reveals it on the shared Chronicle map (with a subtle discovery toast for party members). |
| **Wardfires Lit & Fast-Travel Network** | **World-Scoped** | Any player lighting a Wardfire unlocks it for the Chronicle; resting refills only the resting player's Flasks and sets *their* personal respawn Wardfire. |
| **Living Settlements, Markets, Caravans, Sieges, Reputation Tiers, 5-Era Empire & Wonders** | **World-Scoped** | Ticks off-screen as one cohesive world (`<0.05 ms/tick` for 300+ settlements). Any player trading, completing town contracts, or defending a siege improves the shared settlement. |
| **Main Story (`Hollow Crown`) Milestones & World Boss Kills** | **World-Scoped** | Shared story progression so co-op friends play one campaign together. If a friend joins a Chronicle mid-campaign, they automatically inherit completed main-story world unlocks (and can read missed lore entries in the Chronicle Ledger). |
| **Guild Contracts & Side Quests** | **Party-Shared / Player-Claimed** | A player accepts a contract from a Quest Board (`owner_uuid`). Party members within `128` blocks (or linked via Party sync) share kill/collection progress and each receive individual reward payouts on turn-in. Unshared solo contracts remain private to `owner_uuid`. |
| **Inventory, Equipment, Relics, Currency, Guild Rank, XP, Combat Stats, Flask Upgrades** | **Player-Scoped (`player_uuid`)** | Strictly per-player in `player_profiles`. No shared wallet conflicts. |
| **Boss & Lair Chest Loot** | **Instanced Per Participant** | Every player who dealt damage or supported within the encounter radius gets their own rolled loot table drop/chest instance (eliminates loot stealing). Boss max HP & posture scale smoothly by `+45%` per additional nearby player (`N >= 2`). |
| **Voiced NPC Dialogue & Faction Choices** | **Initiator-Driven + Co-Op Observe/Vote** | The player who starts dialogue controls line advancement and hears full audio; nearby co-op friends within `16` blocks can press `[F]` to listen in with synchronized subtitles. For major world-altering story/faction decisions, nearby players see a 10-second vote prompt (host breaks ties). |

---

## 4. World Persistence, Schema Migrations & Cross-Store Crash Recovery

Every Chronicle lives in one self-contained directory (`<saves>/<chronicle_slug>/`):

```text
<chronicle_slug>/
├── chronicle.toml                  # Human-readable metadata (name, icon, last_played, worldgen_version)
├── level.dat                       # MC 26.3 root metadata + world_checkpoint_epoch
├── region/                         # PunyPumpkin Pump v2 binary chunks (.pump)
├── guildmark/
│   ├── chronicle.sqlite            # Authoritative SQLite DB (WAL mode, foreign_keys=ON)
│   ├── chronicle.sqlite-wal
│   ├── chronicle.sqlite-shm
│   ├── worldgen_snapshot.json      # Immutable terrain & landmark preset frozen at world creation
│   └── backups/
│       ├── pre-migration-v0002.sqlite
│       └── checkpoint-last-good.sqlite
```

### 4.1 Versioned SQLite Schema & Safe Migrations
- **Engine:** Embedded SQLite (`rusqlite`, bundled statically — zero external DB install), configured with `PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;` (elevated to `PRAGMA wal_checkpoint(TRUNCATE)` on Barrier Checkpoints).
- **Schema Families (replacing Guildmark's 53 `SavedData` stores + 51 `AttachmentType`s):**
  1. `schema_migrations` (`version INTEGER PRIMARY KEY`, `applied_at`, `checksum`, `app_version`)
  2. `world_meta` (`chronicle_id`, `host_player_uuid`, `worldgen_version`, `world_era`, `checkpoint_epoch`, `created_at`, `playtime_secs`)
  3. `registry_id_map` (`kind`, `key`, `numeric_id`, `retired`, `alias_target` — see `04-ASSETS-RENDERING-AND-UI-PIPELINE.md`)
  4. `regions_and_landmarks` (discovered regions, fog-of-war bitsets, capitals, villages, roads, lairs, wardfires, wonders)
  5. `living_world` (settlement populations, treasuries, market prices, active caravans, townsfolk NPC records, active sieges, faction standings, empire vassals)
  6. `player_profiles` (keyed by `player_uuid`: guild rank, XP, currency, combat stats, respawn wardfire, serialized inventory/equipment overflow, discovered lore)
  7. `quests_and_story` (active/completed contracts with `owner_uuid` + party sharing flags, main story flags, boss respawn timestamps)
  8. `pending_block_mutations` (cross-store crash-recovery journal — see §4.2)
- **Migration Rules:**
  - Migrations are strictly **sequential, forward-only, deterministic SQL files** (`V0001__initial.sql`, `V0002__...`). Never edit a shipped migration file.
  - Before applying any pending migration on startup, `guildmark-server` creates an atomic SQLite online backup at `guildmark/backups/pre-migration-v<old>.sqlite`. If migration fails, the server refuses to corrupt the Chronicle, rolls back cleanly, and reports the exact error to the Launcher.
  - Downgrade protection: if `db.version > binary.max_supported_version`, refuse to open and tell the user to update Guildmark rather than silently truncating unknown columns.

### 4.2 Cross-Store Crash Recovery (`Pump` v2 Chunks <-> `chronicle.sqlite`)

A hard power cut or `SIGKILL` can interrupt an operation that touches **both** voxel chunks (`region/*.pump`) and RPG state (`chronicle.sqlite`) — for example: constructing a Village/Capital/Era V Wonder stage, placing or destroying a Wardfire block, carving a siege breach, or placing a quest chest.

To make split-brain world corruption impossible:

1. **Atomic Chunk Writes:** PunyPumpkin writes modified `.pump` region/chunk payloads via write-to-temp + `fsync` + atomic `rename` (never in-place partial overwrite of live region headers).
2. **Write-Ahead `pending_block_mutations` Journal (Two-Phase Commit):**
   - **Phase 1 (Intent):** Before modifying chunks for any multi-block RPG world event, `guildmark-server` commits an intent row in `chronicle.sqlite`:
     `(mutation_id, kind, target_chunks_json, payload_blob, status='IN_PROGRESS', checkpoint_epoch)`.
   - **Phase 2 (Apply & Flush):** PunyPumpkin applies the deterministic voxel edits to the target chunks and flushes those chunks atomically to disk.
   - **Phase 3 (Finalize):** `guildmark-server` updates `status='COMMITTED'` (and increments `world_meta.checkpoint_epoch`) in SQLite.
3. **Startup Recovery Protocol (Runs Before Any Player Joins):**
   - SQLite automatically replays its WAL on open (`PRAGMA integrity_check` quick-check).
   - Compare `level.dat`'s `world_checkpoint_epoch` with `world_meta.checkpoint_epoch`.
   - Scan `pending_block_mutations WHERE status = 'IN_PROGRESS'`: because every RPG world mutation is **deterministic and idempotent**, the server cleanly re-applies each unfinished mutation to its target chunks, flushes them, and marks them `COMMITTED`.
   - Periodic **Barrier Checkpoints** (every 5 minutes + on graceful shutdown + on major Era/Boss milestones) quiesce dirty chunk writes, flush `Pump` v2, run `PRAGMA wal_checkpoint(TRUNCATE)`, sync `checkpoint_epoch` into `level.dat`, and rotate `backups/checkpoint-last-good.sqlite`.
   - If a chunk region file fails CRC/magic validation on load, PunyPumpkin logs the exact corrupted chunk coordinates and regenerates only that damaged chunk from its pinned `worldgen_version` + replays committed landmarks intersecting it — never crashing the entire Chronicle.

---

## 5. Custom Binary Wire Protocol (`guildmark:*` over MC 26.3)

We keep standard Minecraft 26.3 framing for vanilla chunks, block updates, movement, vanilla entities, and survival inventories, and layer **versioned binary `CCustomPayload` / `SCustomPayload` channels** under `guildmark:*` (plus `punypumpkin:continental_lod` v3).

Guildmark's 294 NeoForge payload classes consolidate cleanly into **11 cohesive channels** serialized with versioned compact binary encoding (`postcard` or length-prefixed little-endian frames, zstd/deflate-compressed when > 1 KiB):

| Channel ID | Direction | Purpose |
|---|---|---|
| `punypumpkin:continental_lod` | S -> C | **v3 handshake:** `worldgen_version: u32`, `seed: u64`, `min_y: i32`, `height: i32`, `preset_hash: u64`, `world_era: u8`, `built_wonders_mask: u64` |
| `guildmark:hello` | C <-> S | Protocol version, client/server crate rev hash, player identity verification, feature capabilities |
| `guildmark:registry_sync` | S -> C | Persistent per-world `(kind, key -> numeric_id)` table + `registry_hash` (see Doc `04`) |
| `guildmark:bootstrap` | S -> C | Initial player RPG snapshot (rank, stats, Flasks, active contracts, discovered regions, current `RegionKind`, world era) sent before first interactive frame |
| `guildmark:combat` | C <-> S | Combat intents (swing, parry, dodge, spell cast, Flask drink), authoritative poise/stamina/posture deltas, boss bars, animation trigger cues |
| `guildmark:quest` | C <-> S | Quest board listings, contract accept/abandon/turn-in, shared party objective updates, Ledger lore & rank promotions |
| `guildmark:dialogue` | C <-> S | Voiced NPC dialogue open/line/choices, over-the-shoulder camera target entity, voice clip key + subtitle, Co-Op vote prompts |
| `guildmark:world_map` | C <-> S | Fog-of-war tile bitsets, discovered settlement/wardfire/capital/lair pins, live caravan/party icons, custom player markers |
| `guildmark:settlement` | C <-> S | Living village/capital UIs (market buy/sell, homestead/mill/industry orders, guild halls, coach fast-travel, siege banners, Empire/Wonder progress) |
| `guildmark:audio_atmo` | S -> C | Region transition banner, dynamic music state override (combat/boss/festival/story), spatial custom SFX triggers |
| `guildmark:session` | C <-> S | Solo pause toggle, Co-Op invite status, graceful host-shutdown warning, input-probe RTT ack for TTI benchmarking |

### Handshake Hard Failure Policy
If `guildmark:hello` detects a mismatched `protocol_version`, unsupported `worldgen_version`, or missing required asset pack hash, the server immediately sends a human-readable disconnect message telling the player which component is out of date — never permitting silent visual corruption or desynced IDs.
