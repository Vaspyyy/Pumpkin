<!-- CANONICAL: Vaspyyy/Pumpkin/docs/guildmark-fusion/06-AGENT-PLAYBOOK-AND-VERIFICATION.md | Do not edit mirrors directly; run: python3 tools/sync_guildmark_docs.py --update-manifest --sync -->

# 06 — AI Agent Operational Playbook & Verification Gates

This is the day-to-day execution handbook for AI coding agents working across **PunyPumpkin**, **PunyHorizon**, **Guildmark (Reference)**, and the canonical **Guildmark Rust Workspace**. Read this before compiling, editing, or running tests.

---

## 1. Critical Rules & Common Traps (Read Before Touching Code)

1. **PunyHorizon Binary Build Trap (`-p horizon-game`, NEVER `-p horizon-client`):**
   - `cargo build --profile fast -p horizon-client` only builds `libhorizon_client.rlib` and **DOES NOT relink `target/fast/horizon-client`!**
   - **ALWAYS** build the executable with:
     ```bash
     cargo build --profile fast -p horizon-game
     ```
   - Install atomically when updating the local launcher binary: `cp target/fast/horizon-client <dst>.new && mv -f <dst>.new <dst>`.
2. **Never Edit Mirrored Docs Directly:**
   - Canonical docs live **only** in PunyPumpkin: `docs/guildmark-fusion/`.
   - After editing any doc in PunyPumpkin, **always** run:
     ```bash
     python3 tools/sync_guildmark_docs.py --update-manifest --sync
     python3 tools/sync_guildmark_docs.py --check
     ```
   - If you open PunyHorizon or Guildmark and `--check` fails, stop and sync from PunyPumpkin before trusting a stale spec.
3. **Never Hand-Copy Shared Crates (Use Canonical Git `rev` + Local `[patch]`):**
   - Shared crates (`guildmark-*`, and `pumpkin-reterraforged` once migrated in Phase A) have one canonical source pinned by exact 40-char Git SHA (`rev = "..."`).
   - During simultaneous local edits across repos, use an untracked `.cargo/config.toml` `[patch]` override. Before committing/pushing, commit the shared crate first, bump `rev` in both PunyPumpkin & PunyHorizon `Cargo.toml`, run `cargo check`, and confirm both `Cargo.lock` files point to the identical commit SHA.
4. **Git Remotes & Pull Requests:**
   - **PunyPumpkin:** Push ONLY to `fork` (`Vaspyyy/Pumpkin.git`). **NEVER** push to `origin` (`Pumpkin-MC/Pumpkin.git`).
   - **PunyHorizon:** Push ONLY to `fork` (`Vaspyyy/horizon-fork.git`). **NEVER** push to `origin`.
   - **Guildmark:** `origin` is the user's own `Vaspyyy/Guildmark.git`. Leave untracked `.kotlin/` untouched. Do not modify Kotlin gameplay code unless explicitly asked.
   - **NEVER** open pull requests autonomously on any repository.
5. **Isolated Test Runs (Never Pollute User State or Repo):**
   - Always run PunyPumpkin servers and GameTests from a `mktemp -d` scratch directory so world files stay out of the repo.
   - PunyPumpkin's config file is `pumpkin.toml` with `address = "0.0.0.0:<port>"` (use an isolated port like `25599` for E2E tests and verify TCP bind before launching the client).
   - Always isolate PunyHorizon runs using `mktemp -d` dirs for `HORIZON_HOME`, `HORIZON_LAUNCHER_HOME`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, plus `HORIZON_LAUNCHER_NO_SELF_UPDATE=1`, `HORIZON_NO_AUDIO=1`, `--offscreen` (unless the user explicitly asked to view a live window), and `--game-dir <scratch>`.
6. **Hardware & Timing Hygiene:**
   - Before running **any** FPS, MSPT, worldgen, or TTI benchmark, run `pulse load`. If it reports `busy:`, wait or skip timing rather than recording noisy data.

---

## 2. Standard Build, Lint & Test Commands

### PunyPumpkin
```bash
# Fast incremental server build (~10-13s edits, Java-only lean default)
crux cargo build --profile prof-fast -p pumpkin

# Unit tests (terrain, chunks, protocol, RPG logic)
crux cargo test -p pumpkin-reterraforged -p pumpkin-world

# Clippy (zero new warnings allowed; unwrap/expect/panic/println denied in server crates)
crux cargo clippy --all-targets

# Built-in GameTests (run from a scratch dir!)
(cd "$(mktemp -d)" && cargo run --manifest-path /path/to/Pumpkin/Cargo.toml --bin pumpkin --features gametest -- --tests "pumpkin:redstone_*")

# 9-scenario profiler & micro-benchmark harness
crux cargo build --profile prof-fast -p pumpkin-prof-suite
./target/prof-fast/pumpkin-prof-suite --out /tmp/prof-out

# Production server build for this PC (AMD Zen AVX2/FMA/VAES + Fat LTO)
RUSTFLAGS="-C target-cpu=native" crux cargo build --profile release-native -p pumpkin
```

### PunyHorizon & Guildmark Launcher
```bash
# Fast client check while editing individual crates
crux cargo check -p horizon-client-render

# Build actual runnable Vulkan client executable (ALWAYS -p horizon-game!)
crux cargo build --profile fast -p horizon-game

# Build Guildmark Launcher (once forked from horizon/launcher/ in Phase B)
crux cargo build --profile fast --manifest-path launcher/Cargo.toml

# Offscreen Vulkan E2E drive via horizon-ctl (isolated scratch env)
SCRATCH="$(mktemp -d)"
HORIZON_HOME="$SCRATCH/home" XDG_DATA_HOME="$SCRATCH/data" XDG_CONFIG_HOME="$SCRATCH/cfg" HORIZON_NO_AUDIO=1 \
  ./target/fast/horizon-ctl --socket "$SCRATCH/ctl.sock" launch \
    --offscreen --wait --game-dir "$SCRATCH/game" \
    --resources "$PWD/.local/horizon-client/26.3" \
    --quickPlayMultiplayer 127.0.0.1:25599
```

### Frozen Kotlin Reference Navigation (`/home/ransom/Projekte/Guildmark`)
```bash
# Find package layout and symbol definitions quickly (use glint & seek!)
glint -A /home/ransom/Projekte/Guildmark/src/main/kotlin/io/github/vaspyyy/guildmark/<pkg>
seek "class CapitalPlacement" /home/ransom/Projekte/Guildmark/src/main/kotlin
```

---

## 3. Porting Discipline (Kotlin Oracle -> Idiomatic Rust)

When porting a slice from `/home/ransom/Projekte/Guildmark`:
1. **Read the whole Kotlin package first** (constants, data JSONs in `src/main/resources/data/guildmark/`, sound keys in `assets/guildmark/sounds.json`, and lang strings in `assets/guildmark/lang/en_us.json`). Never guess balance values or sound keys from memory.
2. **Preserve player-observable feel & rules; modernize internals:**
   - Replace NeoForge `SavedData` / `AttachmentType` -> `chronicle.sqlite` normalized tables + `schema_migrations`.
   - Replace NeoForge `CustomPacketPayload` spam -> batched binary variants in `guildmark-protocol`.
   - Never block Tokio async workers with SQLite or heavy terrain/simulation work; run CPU work on Rayon or dedicated simulation tick threads and keep SQLite writes batched/WAL-buffered.
3. **Never skip Co-Op rules:** Every new gameplay feature must explicitly declare whether its state is **World-Scoped**, **Player-Scoped (`player_uuid`)**, or **Party-Shared / Instanced** (per Doc `01` §3.4) before implementation.
4. **Never skip persistence/registry safety:** Any new block/item/entity must register via a canonical `guildmark:<key>` string in `registry_id_map`; any new SQLite table/column must ship as a new forward-only `V000N__*.sql` migration with a pre-migration backup test.

---

## 4. Mandatory Verification Gates by Change Type

| Change Type | Required Automated Verification Before Commit |
|---|---|
| **Documentation (`docs/guildmark-fusion/`)** | `python3 tools/sync_guildmark_docs.py --update-manifest --sync && python3 tools/sync_guildmark_docs.py --check` + zero broken relative links |
| **Terrain / Worldgen / LODs** | Golden vector tests for **all** shipped `WorldgenVersion`s (`V1`, `V2`, ...) pass unchanged; `Cargo.lock` canonical Git `rev` matches across PunyPumpkin & PunyHorizon; live offscreen Vulkan 256-chunk E2E confirms handshake log + zero cliff seams + clean screenshot via `lens` |
| **Persistence / Registries** | Forward migration test from previous schema fixture + pre-migration backup creation check; simulated `SIGKILL` recovery test replaying `pending_block_mutations`; append-only `registry_id_map` test proving existing saves survive new/retired IDs |
| **Launcher / Boot / Co-Op** | Automated 3-tier TTI benchmark (**Warm `<1,500 ms`**, **Cold `<3,500 ms`**, **New Chronicle `<2,500 ms`**) measuring true `t_interactive` (`input_ack_rtt_done`); 2-client Co-Op E2E (host + guest join via `friend:<code>`, disconnect & reconnect identity/inventory restore, graceful host shutdown) |
| **RPG Gameplay / Rendering / UI** | Unit tests for server state machines (combat math, quest transitions, settlement tick budget `<0.1 ms/tick` @ 300 villages); live Vulkan E2E visual screenshot verification inspected directly via `read_file` / `lens` |

---

## 5. Performance Budgets Summary

| Metric | Target | Hard Ceiling |
|---|---|---|
| **Warm Start TTI (`CONTINUE`, no pre-warm)** | `< 1,500 ms` | `1,800 ms` |
| **Warm Start TTI (`CONTINUE`, pre-warmed sidecar)** | `< 950 ms` | `1,200 ms` |
| **Cold Start TTI (empty shader/asset cache)** | `< 3,500 ms` | `4,500 ms` |
| **New Chronicle TTI (new seed -> interactive)** | `< 2,500 ms` | `3,200 ms` |
| **Overworld Chunk Generation (`WorldgenVersion::V2`)** | `>= 120 ch/s` (16 threads) | `< 100 ch/s` |
| **Off-Screen Living World Tick (300 villages + caravans)** | `< 0.05 ms/tick` | `0.15 ms/tick` |
| **Server Tick P99 MSPT (Solo & 4-player Co-Op active combat)** | `< 5.0 ms` | `12.0 ms` |
| **Client Vulkan Frame Time (256-chunk LOD + RPG HUD)** | `<= 6.9 ms` (`144+ FPS`) | `11.1 ms` (`90 FPS`) |
