<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/03-GUILDMARK-LAUNCHER-AND-INSTANT-BOOT.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 03 — Guildmark Launcher & Instant-Boot Architecture

This document specifies **Phase B**: forking and reskinning `/home/ransom/Projekte/horizon/launcher/` (`gpui-fast`) into the **Guildmark Launcher** — a dark-iron & burnished-gold RPG entry point with one-click Play, 1-click Co-Op, and measured **Time-To-Interactive (TTI)** under 1.5 seconds (warm start).

---

## 1. Fork & Bloat-Strip Audit (`horizon/launcher/` -> `guildmark-launcher`)

Horizon's existing launcher is already a fast, pure-Rust desktop app built on `gpui-fast` (`wgpu` backend on Linux) with Microsoft account auth, Minecraft 26.3 asset preparation, process supervision, animated CPU-baked scenery, and `horizon-friends` invite handling. Rather than rewriting OS integration from scratch, we fork it cleanly and aggressively rip out non-RPG bloat.

| Module in `horizon/launcher/src/` | Action | Purpose in Guildmark Launcher |
|---|---|---|
| `window_root.rs`, `titlebar.rs`, `widgets.rs`, `theme.rs`, `i18n` | **Keep & Reskin** | Dark-iron & burnished-gold RPG design tokens, carved serif display typography, custom hover/click SFX |
| `horizon-launcher-scenery` (`sky.rs`, `scene.rs`, `art.rs`, `rain.rs`) | **Keep & Reskin** | Animated continental mountain vista with distant walled capital silhouette, drifting mist/embers, day-dusk mood |
| `account.rs`, `profile_heads.rs` (`oo7` / `keyring` / `chacha20poly1305`) | **Keep** | Microsoft sign-in for online Co-Op identity + persistent local offline UUID (`offline_identity.json`) |
| `horizon-platform` / 26.3 asset prep (`startup.rs`, `storage.rs`) | **Keep & Simplify** | One-time preparation of vanilla 26.3 assets + mounting Guildmark's 241 MB asset pack |
| `process/supervisor.rs`, `run_leases.rs`, `play_step.rs` | **Keep & Extend** | Parallel supervision of **both** `pumpkin` (sidecar server) and `horizon-client` (`--quickPlayMultiplayer`), leak-free clean shutdown |
| `worlds.rs`, `worlds_page.rs` | **Keep & Rebrand** | "Chronicles" manager reading `chronicle.toml` + `chronicle.sqlite` metadata (region, playtime, era, `worldgen_version`, backups) |
| `tailscale.rs`, `horizon-friends` invite parser | **Keep** | 1-click Co-Op join (`friend:<code>`) and host invite sharing |
| `packs_page.rs`, `packs.rs`, `sources.rs`, `modpacks`, `rust_toolchain.rs`, `native_mods` | **STRIP** | No Java mod loaders, no Modrinth/CurseForge pack browser, no runtime mod compiler |
| `wardrobe_page.rs`, `wardrobe.rs`, `shop.rs` | **STRIP** | No cosmetics shop or microtransaction wardrobe |
| `servers_page.rs`, `servers.rs`, `server_list.rs`, `partner.rs` | **STRIP** | No official server browser or partner promotions (Solo & Co-Op only) |
| `telemetry.rs`, `update_handoff.rs` (upstream Horizon updater) | **STRIP** | Zero telemetry; no accidental overwrite by upstream Horizon binaries |

---

## 2. RPG Visual, Audio & UX Specification

### 2.1 Dark-Iron & Burnished-Gold Design Tokens
Match Guildmark's established in-game visual language (`Guildmark/src/main/kotlin/.../client/`):
- **Surfaces:** Forged dark iron (`#141518`, `#1C1E23`), recessed slate (`#0D0E11`), translucent smoky scrims over animated scenery.
- **Borders & Accents:** Burnished gold hairlines (`#C8A253`), aged brass hover highlights (`#E2BE6F`), ember/wardfire glow (`#E8833A`) on primary CTA focus, parchment cream text (`#EAE0CC`), muted pewter secondary text (`#9A958A`).
- **Typography:** Carved medieval/fantasy serif display font from `assets/guildmark/font/` for headings and Chronicle titles; crisp high-legibility humanist sans/mono for settings, seeds, and invite codes.
- **Audio:**
  - Plays Guildmark's orchestral title theme (`assets/guildmark/sounds/music/`) softly on launcher open (respecting a mute toggle and smoothly fading out over 300 ms as the game window takes over).
  - Plays Guildmark's stone/iron UI hover & button-press SFX from `assets/guildmark/sounds/ui/`.

### 2.2 One-Click Screen Topology
No multi-tab dashboard clutter. The launcher opens directly onto a full-bleed animated hero canvas:
1. **Top Bar (Minimal):** Guildmark crest + active Chronicle pill (name, current Region, Era, playtime) on the left; compact icon triggers on the right for **Chronicles Drawer**, **Graphics & Shaders**, **Audio**, and **Player Account / Avatar**.
2. **Hero Action Strip (Bottom Center, 3 Bold 1-Click Buttons):**
   - **`CONTINUE`** *(Primary gold-rimmed button)* — Immediately launches the most recently played Chronicle straight into gameplay (`--quickPlayMultiplayer`), zero confirmation dialogs.
   - **`NEW CHRONICLE`** — Compact dark-iron modal: Chronicle Name, Seed (optional, random by default), Difficulty, and one **`FORGE CHRONICLE`** button that creates the world pinned to the latest `WorldgenVersion` and boots directly into it.
   - **`CO-OP / HOST`** — Two clean tabs in a compact modal:
     - *Join a Friend:* Paste a `friend:<code>` invite code (or direct LAN/Tailscale `host:port`) -> **`JOIN CHRONICLE`** (1 click straight into the host's world).
     - *Host a Chronicle:* Pick a local Chronicle -> **`LAUNCH & SHARE`** (starts sidecar PunyPumpkin + PunyHorizon with `horizon-friends` tunnel immediately open and invite code copied to clipboard).

---

## 3. Parallel Boot Pipeline & Sidecar Pre-Warming

```mermaid
sequenceDiagram
    participant U as Player
    participant GL as Guildmark Launcher (gpui-fast)
    participant PK as PunyPumpkin Sidecar (127.0.0.1)
    participant HC as PunyHorizon Vulkan Client

    Note over GL,PK: Optional Warm Mode: Pre-warm last Chronicle sidecar in idle state on launcher hover
    U->>GL: Clicks "CONTINUE" (t = 0 ms)
    par Parallel Launch
        GL->>PK: Spawn pumpkin --world DIR --bind 127.0.0.1:0 --local-token TOK --parent-pid PID
        Note over PK: Open chronicle.sqlite WAL + recovery check + Pump v2 ready (~15-40 ms)
        PK-->>GL: stdout: READY port=P worldgen_version=2
    and
        GL->>HC: Spawn horizon-client --quickPlayMultiplayer 127.0.0.1:P --local-token TOK --guildmark-assets ASSETS
        Note over HC: Vulkan device + cached PSOs + Guildmark asset index (~450-850 ms)
    end
    HC->>PK: MC 26.3 Login (local-token auth <1ms) + guildmark:hello
    PK-->>HC: LoginPlay + continental_lod v3 + registry_sync + guildmark:bootstrap + spawn Pump v2 chunks
    Note over HC: Spawn 3x3 chunk mesh + collision ready + HUD rendered + 256-ch LOD stream begins
    HC->>PK: guildmark:session(InputProbe) -> ack
    HC-->>U: Fully Interactive Player Control (TTI)
```

### Concrete Latency Optimizations
1. **Zero Title-Screen Detour:** Always invoke `horizon-client` with `--quickPlayMultiplayer` (skipping main menu panorama initialization, server list pingers, and title buttons completely).
2. **Loopback Local Auth Bypass (Solo):** For `127.0.0.1` Solo launches, Launcher hands a fresh 32-byte `--local-token` to both sidecar PunyPumpkin and PunyHorizon via inherited pipe/env. PunyPumpkin validates the token + binds the player's verified UUID in `< 1 ms` without blocking on Mojang's HTTPS session API. (Remote Co-Op guests still authenticate via MS online mode when the host is signed in.)
3. **Persistent Vulkan Pipeline & Asset Index Cache:** Store compiled Vulkan pipeline cache (`vk_pipeline.cache`) and pre-indexed Guildmark asset manifest (`guildmark_assets.idx`, invalidated by mtime/hash) in `<launcher-home>/cache/` so warm launches skip directory walking (`6,668` OGGs + `1,098` PNGs are opened lazily on demand via memory-mapped index).
4. **Priority Spawn-First Chunk & LOD Ordering:** PunyPumpkin prioritizes the player's immediate `3x3` spawn chunk ring (`~75 KiB` compressed via `libdeflate`) before outer view-distance rings; PunyHorizon unlocks player movement & input as soon as the `3x3` physics ring + `guildmark:bootstrap` arrive, while streaming `16..256` chunk LOD meshes asynchronously on background threads.
5. **Optional Background Pre-Warm:** When the Launcher opens to a recent Chronicle, an optional setting (`prewarm_last_chronicle = true`) spawns the sidecar PunyPumpkin in `paused` standby after 1 second idle (zero CPU tick cost, ~40 MB RAM) so clicking `CONTINUE` drops server startup to `0 ms`.

---

## 4. Three-Tier Performance Benchmarks (Measuring True Interactivity)

> **Hard Measurement Rule:** Never report "first Vulkan swapchain present" as load time. Every benchmark measures **Time-To-Interactive (TTI)** — the elapsed wall-clock milliseconds from launcher launch trigger (`t = 0`) until **all four** milestones are confirmed inside the live client telemetry log:
> 1. `t_frame_presented`: First non-loading 3D gameplay frame presented.
> 2. `t_physics_ready`: Spawn chunk + immediate `3x3` neighbor ring meshed and collision-active (player grounded, not suspended in void).
> 3. `t_rpg_ready`: `punypumpkin:continental_lod` v3, `guildmark:registry_sync`, and `guildmark:bootstrap` applied (HUD & active `RegionKind` rendered).
> 4. `t_interactive` (**Headline TTI**): Synthetic input probe (camera yaw turn + movement step via `horizon-ctl`) acknowledged by PunyPumpkin (`guildmark:session` ack) and reflected in a new client state frame.

All three startup classes are benchmarked, logged, and regression-gated **separately**:

| Benchmark Tier | Exact Test Setup | Target `t_interactive` (TTI) | Hard Regression Gate | Key Bottlenecks Isolated |
|---|---|---|---|---|
| **1. Warm Start (`CONTINUE`)** | Existing Chronicle; OS page cache warm; Vulkan pipeline cache & `guildmark_assets.idx` present; `prewarm = false` (plus separate reading with `prewarm = true`) | **`< 1,500 ms`** (`< 950 ms` pre-warmed) | `> 1,800 ms` fails check | Vulkan swapchain/device init, `Pump` v2 read, spawn `3x3` meshing, bootstrap packet |
| **2. Cold Start (`CONTINUE`)** | Existing Chronicle; Vulkan shader/pipeline cache cleared + asset index rebuilt (`--cold-cache`) simulating first boot after update/reboot | **`< 3,500 ms`** | `> 4,500 ms` fails check | Shader/PSO compilation, asset directory indexing (`6,668` OGGs + `1,098` PNGs), SQLite cold open |
| **3. New Chronicle Creation (`NEW CHRONICLE`)** | Brand-new random seed (no `region/`, no `chronicle.sqlite`); runs DB migrations, pins `worldgen_version`, runs origin-continent dry spawn search, generates spawn `5x5` chunks + initial nearby village/landmark survey, then enters world | **`< 2,500 ms`** | `> 3,200 ms` fails check | `chronicle.sqlite` schema init, `RtfWorld` initial 128x128 eroded tile build, landmark macro survey, initial chunk generation |

Every benchmark run runs `pulse load` first (skipping timing if the system reports `busy:`), records all 4 sub-stage timestamps (`t_server_ready`, `t_frame_presented`, `t_physics_ready`, `t_rpg_ready`, `t_interactive`) in JSON, and compares against the previous milestone baseline.
