# Pumpkin Fork — Comprehensive Performance Overhaul Checklist

> **Baseline Hardware & Build:** AMD Ryzen 7 5800X (8C / 16T), 62 GiB RAM, Linux, `rustc 1.100.1`, `[profile.prof-fast]` (`opt-level = 3`, `lto = "thin"`, `debug = true`).
> **Fork Policy:** Scope is unconstrained — full subsystem replacements and clean-sheet rebuilds are explicitly in scope where they yield order-of-magnitude speedups.
> **Profiler Harness:** `cargo run --profile prof-fast -p pumpkin-prof-suite -- --out <dir>` (live server: `/profiler start|stop|report|export|entities|diagnostics|web`, or `--profile-on-start --profile-http 127.0.0.1:9464`).

---

## Empirical Baseline Snapshot (Pre-Phase 0)

| Scenario | Workload | Avg MSPT | P95 MSPT | Max MSPT | >50ms Ticks | Span CPU | Heap Churn | Live Threads | Dominant Bottleneck |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| **1A** | 16 Overworld chunks (serial) | — | — | — | — | 140.7 ms (`10.96 ms/ch`) | 176.0 MiB/s | 33 | `noise.aquifer` 19.8%, `surface` 18.8%, `features` 14.3% |
| **1B** | 121 Overworld chunks (concurrent) | — | — | — | — | 4,192.8 ms (`219.4 ch/s`) | 848.4 MiB/s | 73 | `noise` 51.8%, `surface` 18.2%, `features` 11.2% (173 MiB), `structure_refs` 10.2% (172 MiB) |
| **2** | 32 chunks Anvil + Pump + Net | — | — | — | — | 46.8 ms | 1,468.6 MiB/s | 40 | `deserialize_anvil` 366.6 µs vs `deserialize_pump` 53.1 µs; `CChunkData` 81.6 KiB raw |
| **3A** | 500 audited passive mobs (100t) | **1.76 ms** | 2.72 ms | 3.28 ms | 0.0% | 770.7 ms | 629.0 MiB/s | 74 | `goal_selector_tick` 22.8% (248k locks), `islands` plan 0.57 ms/t (64% of exec) |
| **3B** | 500 mixed AI + 125 villagers (100t) | **131.20 ms** | 167.14 ms | 261.91 ms | **100.0%** | 25,950.3 ms | 1,565.6 MiB/s | 79 | `poi.sections_to_village` 40.1% (**18.4 GiB / 300M allocs!**), 0% parallel islands |
| **3C** | 1,500 dense mob crowd (60t) | **21.90 ms** | 24.14 ms | 25.15 ms | 0.0% | 1,329.3 ms | 369.4 MiB/s | 79 | `goal_selector` 26.6% (545k locks), `push_entities` 19.2%, `get_entity_collisions` 12.8% (203 MiB wasted) |
| **4** | 24 TCP bots (VD=6) + 300 mobs (80t) | **30.54 ms** | 41.14 ms | 53.26 ms | 1.2% | 36,967.8 ms | **2,096.1 MiB/s** | 98 | `outbound.compress` 19.9% (7.3s), `chunk_write_data` 2.22 GiB, `inbound.decomp` 1.39 GiB, 365k ctx sw |
| **5A** | 1,000 TNT chain + 250 mobs (90t) | **18.26 ms** | 66.13 ms | 163.22 ms | **11.1%** | 1,680.4 ms | 252.1 MiB/s | 98 | `tnt` 36.8%, `entity.index_rebuild` 16.8% (1,973 rebuilds), `send_block_updated` 8.2% (8.52M visits) |
| **5B** | 800 hoppers + 400 chests + 256 redstone (80t) | **0.70 ms** | 1.23 ms | 5.37 ms | 0.0% | 228.8 ms | 79.6 MiB/s | 122 | `redstone_wire_update` 34.0% (159k wire / 324k neighbor / 345k plugin checks), 1,170 palette rescans |

### Micro-Benchmark Baseline

| Operation | Baseline | Notes |
| :--- | ---: | :--- |
| `BlockPalette::get` (Indexed) | **1.5 ns/op** | Already fast — keep |
| `BlockPalette::set` (existing state) | **6.1 ns/op** | Already fast — keep |
| `BlockPalette::set` (`count -> 0` `swap_remove`) | **806.1 ns/op** | 132× cliff (full 4,096-byte rescan) |
| `BlockPalette::set` (`Homogeneous -> Hetero`) | **8,684.8 ns/op** | 1,424× cliff (8 KiB temp cube + double scan) |
| `[AtomicU64; 6]` 8-thread mixed R/W | **0.5 ns/op** | True lock-free 48B |
| `AtomicCell<BoundingBox>` 8-thread mixed R/W | **1.5 ns/op** | 3× slower (Crossbeam 67-entry global seqlock contention) |
| `zlib-rs` Level 1 (real `CChunkData`) | **1,531.1 MiB/s** | 48.6 µs/chunk (78 KiB -> 9.4 KiB) |
| `zrip` zstd Level 1 (real `CChunkData`) | **1,474.9 MiB/s** | 50.5 µs/chunk (78 KiB -> 7.3 KiB) |
| `zlib-rs` Level 4 (current default) | **465.8 MiB/s** | 159.8 µs/chunk (3.3× slower than L1) |
| `AES-128-CFB8` encrypt / decrypt | **67.8 / 68.5 MiB/s** | 22.6× slower than zlib L1; runs synchronously on Tokio workers |
| `Pump` serialize / deserialize | **9.2 / 53.1 µs/chunk** | Already fast (16× / 6.9× faster than Anvil) |
| `Anvil` serialize / deserialize | **146.8 / 366.6 µs/chunk** | Full `NbtCompound` DOM (`size_of::<NbtTag>() == 56B`, SipHash) |

---

## Theoretical Speedup Targets

```mermaid
flowchart LR
    B["Baseline Fork\n3B: 131.2 mspt\n4 (24 bots): 30.5 mspt\n3C (1500 mobs): 21.9 mspt\n5A (1k TNT): 163ms max\n1B Gen: 219 ch/s"]
    P0["Phase 0: Drop-In Nukes\n3B: ~6-12 mspt (11-22x)\n4: ~7-12 mspt (2.5-4x)\n3C: ~10-14 mspt (1.6-2.2x)\n5A: ~60-90ms max (2-3x)\n1B Gen: ~260-320 ch/s (1.3x)"]
    P15["Phases 1-5: Clean-Sheet Endgame\n3B: <2.0 mspt (65x+)\n4 (24 bots): <2.5 mspt (12x+)\n3C (1500 mobs): <2.0 mspt (11x+)\n5A (1k TNT): <15ms max (11x+)\n1B Gen: 900-1,200 ch/s (4.5-5.5x)"]

    B -->|"1-2 days\nPOI cache, mimalloc, Light::Empty,\nchunk wire cache, coalescing, guards"| P0
    P0 -->|"5 subsystem rebuilds\nSoA/Folia ECS, SIMD worldgen,\nStarlight, Zero-Copy Net, AltCurrent"| P15
```

| Workload / Metric | Baseline | Phase 0 Target | Phase 0 Gain | Phases 1–5 Endgame Target | Total Gain |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **3B: 500 Mixed AI + Villagers (Avg MSPT)** | 131.20 ms | **6.0 – 12.0 ms** | **11× – 22×** | **< 2.0 ms** | **65×+** |
| **3B: Heap Alloc Churn (100 ticks)** | 20,628 MiB | **< 600 MiB** | **35×+** | **< 40 MiB** | **500×+** |
| **4: 24 TCP Bots + 300 Mobs (Avg MSPT)** | 30.54 ms | **8.0 – 14.0 ms** | **2.2× – 3.8×** | **< 2.5 ms** | **12×+** |
| **4: Network + Chunk CPU (3s window)** | 12.31 s | **< 2.5 s** | **5×+** | **< 0.4 s** | **30×+** |
| **4: Heap Alloc Rate (MiB/s)** | 2,096 MiB/s | **< 450 MiB/s** | **4.6×+** | **< 80 MiB/s** | **26×+** |
| **3C: 1,500 Dense Mob Crowd (Avg MSPT)** | 21.90 ms | **11.0 – 15.0 ms** | **1.5× – 2.0×** | **< 2.0 ms** | **11×+** |
| **5A: 1,000 TNT + 250 Mobs (P99 / Max MSPT)** | 113 / 163 ms | **55 / 85 ms** | **1.9× – 2.1×** | **< 12 / 18 ms** | **9× – 10×** |
| **5B: 800 Hoppers + Redstone (Wire CPU)** | 166.3 ms | **110 – 130 ms** | **1.3× – 1.5×** | **< 8 ms** | **20×+** |
| **1B: Concurrent Worldgen (16T Ryzen 5800X)** | 219 ch/s | **260 – 320 ch/s** | **1.2× – 1.5×** | **900 – 1,200 ch/s** | **4.5× – 5.5×** |
| **Raw `CChunkData` Wire Payload** | 81.6 KiB | **~51 KiB** | **1.6× smaller** | **~45 KiB** | **1.8× smaller** |
| **Live OS Threads (16-CPU host)** | 73 – 122 | **24 – 36** | **3× – 4× fewer** | **16 – 20 pinned** | **6× fewer** |
| **Max Sustained Players @ 20 TPS (est.)** | ~35 – 50 | **~150 – 250** | **4× – 5×** | **1,000 – 2,000+** | **25× – 40×** |

---

## What's Already Fast (Preserve)

- [x] **Pump binary chunk codec** (`9.2 µs` serialize / `53.1 µs` deserialize) — keep and promote as default fork storage format.
- [x] **`zlib-rs` L1 & `zrip` zstd L1** (`1,531` / `1,475 MiB/s`) — compression engine speed is already near memory bandwidth; eliminate duplicate work and drop default level from L4 to L1.
- [x] **Indexed `BlockPalette::get` & steady-state `set`** (`1.5 ns` / `6.1 ns`) — preserve flat indexed lookup; fix only `swap_remove` and `Homogeneous -> Hetero`.
- [x] **Parallel block entities & random ticks** (`0.70 mspt` for 800 hoppers + 400 chests + `RTS=30`).

---

## Phase 0: Immediate Drop-In Nukes (COMPLETED)

- [x] **0.1 Nuke `PoiStorage::sections_to_village` O(N³) scan & path-formatting alloc storm**
  - Target: `crates/pumpkin-world/src/poi/mod.rs`
  - Done: Check `self.regions.contains_key` before `region_path` formatting; replaced 2,197-section shell scan with lazy multi-source BFS `village_centers` + `village_distances` map.
  - **Measured:** `poi.sections_to_village` dropped from **10,413 ms + 18.4 GiB (300M allocs)** to negligible noise; `mob.brain_tick` dropped **36.1×** (`826.3 -> 22.9 µs`); 3B avg MSPT **131.20 -> 26.93 ms (4.87×)**, 3B heap **20.6 GiB -> 2.23 GiB (9.2×)**.
- [x] **0.2 Switch global allocator to `mimalloc`**
  - Target: `Cargo.toml`, `crates/pumpkin-profiler/Cargo.toml`, `crates/pumpkin-profiler/src/alloc_tracker.rs`
  - Done: Wrapped `mimalloc::MiMalloc` inside `TrackingAllocator`.
  - **Measured:** Anvil deserialization jumped **1.76×** (`366.6 -> 208.3 µs/chunk`); live RSS dropped **-51.5%** (`3,265 -> 1,583 MiB`) and peak RSS dropped **-1.3 GiB** (`3,824 -> 2,523 MiB`).
- [x] **0.3 Fix `LightContainer::fill(v)` -> `LightContainer::Empty(v)`**
  - Target: `crates/pumpkin-world/src/chunk/format/mod.rs`, `crates/pumpkin-core/src/net/java/chunk_data/{light,v1_18,util}.rs`
  - Done: Changed `fill(v)` to `Empty(v & 0x0F)` and added zero-alloc `as_bytes_if_nonzero()` backed by static uniform nibble arrays for wire/Anvil/Pump parity.
  - **Measured:** `LightSkyFullAllocFromFill` dropped to **0** (1A wasted sky sections **240/384 -> 4/384**); `light.worldgen_sky` allocs dropped **5.2×** (`7.86 -> 1.50 MiB` in 1B).
- [x] **0.4 Persistent dirty-epoch pre-encoded & pre-compressed chunk wire cache + default zlib L1**
  - Target: `crates/pumpkin-protocol/src/java/packet_encoder.rs`, `crates/pumpkin-core/src/net/chunk_sender.rs`, `crates/pumpkin-core/src/net/java/mod.rs`, `crates/pumpkin-core/src/entity/player.rs`, `crates/pumpkin-core/src/world/mod.rs`, `crates/pumpkin-config/src/networking/compression.rs`
  - Done: Removed per-tick `encoded_chunk_cache.clear()`, added targeted chunk+border invalidation on block/block-entity mutations, added thread-local `pre_frame_packet` caching compressed chunk frames once across all players, lowered default zlib level `4 -> 1`.
  - **Measured:** Scenario 4 cache hit rate **45.1% -> 93.9%**; `net.outbound.compress` CPU **7,342 -> 105.7 ms (69.4× faster!!)**; `player.chunk_write_data` allocs **2,221 -> 236 MiB (9.4× less)**; `world.players_tick` **6.99 -> 1.02 ms (6.85× faster)**; `spawn_blocking` offloads **1,339 -> 0**.
- [x] **0.5 Fix `Outgoing` tick coalescing, `frame_scratch`, `BufWriter` size, & `ZlibDecoder` reuse**
  - Target: `crates/pumpkin-core/src/net/java/outgoing.rs`, `crates/pumpkin-core/src/net/java/mod.rs`, `crates/pumpkin-core/src/net/java/pending.rs`, `crates/pumpkin-protocol/src/java/packet_decoder.rs`
  - Done: Added `OutgoingPacket::PreFramed` & `OutgoingPacket::Batch`, mid-tick `suspended_batch` coalescing, `frame_scratch` reuse across batches, 64 KiB `BufWriter` / 32 KiB `BufReader`, and persistent `flate2::Decompress` + scratch buffer on `TCPNetworkDecoder`.
  - **Measured:** Scenario 4 writer wakeups **122,804 -> 3,777 (32.5× fewer)**; `net.inbound.decompress` allocs **1,395 MiB -> 0.00 MiB (100% eliminated)** + **1.56× faster**; `net.outbound.frame_batch` allocs **362 MiB -> ~0 MiB**.
- [x] **0.6 `AtomicU64` plugin event bloom fast path**
  - Target: `crates/pumpkin-core/src/plugin/mod.rs`, `crates/pumpkin-core/src/net/java/mod.rs`
  - Done: Added compile-time FNV-1a 2-bit `event_bloom: AtomicU64` fast exit to `has_handlers`, `fire`, and `fire_blocking`, plus zero-refcount `ArcSwap::load()` guard in `translate_outgoing`.
  - **Measured:** `translate_outgoing` runs in **0.1 µs/call** with **0 allocs** across 709k calls.
- [x] **0.7 `bedrock_player_count: AtomicU32` guard on `World`**
  - Target: `crates/pumpkin-core/src/world/mod.rs`, `crates/pumpkin-core/src/world/entity_tracker.rs`
  - Done: Track live Bedrock player count; skip Bedrock block/water packets in `flush_block_updates` and skip `send_bedrock_move` in `EntityTracker` when 0.
  - **Measured:** `BedrockWastedBlockPackets` dropped from **9,215 (5A) / 3,542 (5B) -> 0**; `send_bedrock_move` (`16.6 ms` in 3C) **100% eliminated**.
- [x] **0.8 `EntityIndex` collidable fast path & zero-alloc `PathNavigation::get_path_type` + `PathType` LUT**
  - Target: `crates/pumpkin-core/src/entity/{mod,vehicle/boat,decoration/cushion,mob/mod,mob/shulker,passive/happy_ghast/mod}.rs`, `crates/pumpkin-core/src/world/mod.rs`, `crates/pumpkin-core/src/entity/ai/pathfinder/{mod,pathfinding_context}.rs`
  - Done: Added `collidable_entity_count: AtomicU32` fast exit to `get_entity_collisions`, flat `OnceLock<Box<[PathType]>>` LUT indexed by `BlockStateId`, `PathfindingContext::without_cache`, and reusable `PathTypeCache` on `PathNavigation`.
  - **Measured:** `get_entity_collisions` (**170.6 ms + 203 MiB** in 3C) **100% eliminated**; `mob.path_get_path_type` (**42.9 MiB / 72 KiB per call** in 3B) **100% eliminated**.
- [x] **0.9 Lazy O(1) block-change log for `PathNavigation` invalidation**
  - Target: `crates/pumpkin-core/src/world/mod.rs`, `crates/pumpkin-core/src/entity/mob/mod.rs`
  - Done: Replaced O(N) entity scan in `World::send_block_updated` with bounded O(1) `recent_navigation_changes` ring log polled lazily via `navigation_change_sequence` by mobs with active paths.
  - **Measured:** `send_block_updated` (**8.52M entity visits, 137.2 ms + 106.6 MiB** in 5A) **100% eliminated**; `block.set_state` dropped **2.95×** (`23.0 -> 7.8 µs`); 5A max spike dropped **163.2 -> 109.3 ms**.
- [x] **0.10 Consolidate oversubscribed thread pools**
  - Target: `crates/pumpkin-world/src/chunk_system/schedule.rs`, `crates/pumpkin-core/src/server/mod.rs`, `crates/pumpkin/src/main.rs`
  - Done: Shared bounded `SHARED_GENERATION_POOL`, `SHARED_SIMULATION_POOL`, `SHARED_COMPUTE_POOL`, and bounded global Rayon pool.
  - **Measured:** Peak live OS threads dropped **122 -> 77**; Scenario 3A involuntary ctx switches dropped **80×** (`32,914 -> 413`); Scenario 4 involuntary ctx switches dropped **2.96×** (`364,650 -> 123,015`).

---

## Phase 1: Hybrid SoA/ECS Entity Engine + Folia-Style Static Region Ownership (COMPLETED)

- [x] **1.1 Nuke `GoalSelector` per-goal `Mutex` + `Condvar` + `Arc<RegisteredGoal>` lock storm**
  - Target: `crates/pumpkin-core/src/entity/ai/goal/goal_selector.rs`, `crates/pumpkin-core/src/entity/ai/goal/mod.rs`
  - Done: Replaced per-goal `Arc<RegisteredGoal>` + `Mutex<GoalSlot>` + `Condvar` + `AtomicCell<Controls>` + 3× `Arc<Vec>` snapshots per tick with a flat single-checkout `GoalSelector` (`Vec<Option<GoalEntry>>`), lock-free `disabled_controls: AtomicU8`, lock-free `goal_count` / `running_count` empty fast-exits (0 locks on empty `target_selector`), and deferred re-entrant mutation queue (`has_pending_ops: AtomicBool`).
  - **Measured:** `mob.goal_selector_tick` dropped **5.72×** in 3A (`140.16 -> 24.50 ms`), **2.88×** in 3C (`362.85 -> 126.16 ms`), **1.79×** in 3B (`385.90 -> 215.01 ms`), and **1.77×** in 4 (`210.99 -> 119.15 ms`).
- [x] **1.2 Nuke `AtomicCell<BoundingBox>` / `AtomicCell<Vector3<f64>>` global 67-seqlock table & `EntityBoundingBox` RwLock**
  - Target: `crates/pumpkin-core/src/entity/atomic.rs`, `crates/pumpkin-core/src/entity/{mod,living,mob/mod}.rs`, `crates/pumpkin-core/src/world/entity_tracker.rs`
  - Done: Built zero-`unsafe` wait-free (`AtomicVec2i`, `AtomicRot3`) and per-instance seqlock (`AtomicVec3`, `AtomicOptVec3`, `AtomicBoundingBox`, `AtomicBlockPos`, `AtomicOptBlockPos`, `AtomicVec3i`, `AtomicDimensions`, `AtomicOptDimensions`, `AtomicOptUuid`) primitives eliminating Crossbeam's 67-entry global seqlock table across `Entity`, `LivingEntity`, `MobEntity`, `TrackedEntity`, and `EntityIndex`. Replaced `EntityBoundingBox`'s `RwLock<Weak<EntityIndex>>` with zero-refcount `ArcSwap<EntityIndex>`.
  - **Measured:** Zero cross-entity seqlock contention under 8-thread parallel region waves (`9.75` effective cores in 3B, `10.47` in 4).
- [x] **1.3 Nuke `EntityIndex` full `ArcSwap` O(N) rebuilds -> Incremental O(1) SoA Slot-Map**
  - Target: `crates/pumpkin-core/src/world/entity_index.rs`, `crates/pumpkin-core/src/world/{mod,game_event}.rs`, `crates/pumpkin-core/src/entity/mob/mod.rs`
  - Done: Rebuilt `EntityIndex` & `PlayerIndex` as O(1) incremental SoA slot-maps with free-slot recycling, monotonic `ranks` for exact list order, `swap_remove` cell eviction, single-cell fast-path queries, intersect-before-sort filtering, reusable TLS `SCRATCH_SLOTS`, lock-guarded `ArcSwap` checks eliminating stale-snapshot rebuild races, and O(1) `contains_uuid` replacing O(N) spawn scans.
  - **Measured:** `entity_index.rebuilds` dropped to **0** across every entity scenario — **1,897 -> 0** in 5A (`218.95 ms + 58.0 MiB` eliminated), **559 -> 0** in 4 (`69.0 ms + 10.9 MiB` eliminated), **373 -> 0** in 3B (`54.8 ms + 8.4 MiB` eliminated).
- [x] **1.4 Nuke dynamic per-tick `EntityIslands` planner -> Folia-Style 4-Wave Static Spatial Regions**
  - Target: `crates/pumpkin-core/src/world/region_scheduler.rs`, `crates/pumpkin-core/src/world/mod.rs`
  - Done: Replaced per-tick reach collection, conservative resolution, block-write pruning, and union-find partitioning in `World::tick` with a reusable zero-alloc 2×2-chunk (32×32-block) 4-wave checkerboard `RegionScheduler` (`color = ((rx & 1) << 1) | (rz & 1)`).
  - **Measured:** Parallel ticks jumped **0% -> 100%** in 3B (`100/100`), 4 (`80/80`), and 5A (`90/90`); `world.entities_islands_plan` dropped **7.8×** in 3A (`2.50 ms + 13.84 MiB -> 0.32 ms + 0.00 MiB`), **5.5×** in 3B (`4.79 ms + 14.80 MiB -> 0.87 ms + 0.09 MiB`), and **3.6×** in 4 (`2.59 ms + 7.54 MiB -> 0.71 ms + 0.04 MiB`). *(Note: for tiny <1.5 ms worlds like 3A, 4 external Tokio->Rayon barriers add ~0.47 ms/tick; Phase 5 unified simulation pool will eliminate that barrier overhead.)*
- [x] **1.5 Optimize dense crowd physics (`push_entities`, `Scoreboard` guard, `on_climbable`, & chunk-batched `collect_block_collisions`)**
  - Target: `crates/pumpkin-core/src/world/scoreboard.rs`, `crates/pumpkin-core/src/entity/{living,mod,player}.rs`, `crates/pumpkin-core/src/world/mod.rs`
  - Done: Added lock-free `has_teams: Arc<AtomicBool>` mirror on `Scoreboard`/`World` skipping mutex locks in `get_team` and `push_entities`; rewrote `LivingEntity::push_entities` with TLS reusable buffer + `collect_all_at_box_excluding`; added air fast-exit to `LivingEntity::on_climbable`; replaced per-block `DashMap`+`RwLock` lookups in `get_block_collisions` with single-lock-per-chunk `collect_block_collisions` + `BlockPalette::Homogeneous(AIR)` skip + TLS scratch buffers.
  - **Measured:** 3C `living.push_entities` dropped **278.49 ms (195.15 MiB) -> 157.24 ms (0.00 MiB!!)**; `entity.get_block_collisions` dropped **2.23×–2.36×** with **0.00 MiB** allocs across 3A, 3B, 3C, 4, and 5A (`25.64 -> 0.00 MiB` in 3C, `24.94 -> 0.00 MiB` in 3B); total 3C heap dropped **4.87×** (`280.6 -> 57.6 MiB`, **8.45× vs Baseline**).

---

## Phase 2: Compiled Tile-Fused Mask-Driven SIMD Worldgen Engine

- [x] **2.1 Precomputed-axis `PerlinNoise` / `SmearedPerlinNoise` + bucketed `DensityBuffer` pool + fast `populate_noise`**
  - Target: `crates/pumpkin-util/src/noise/{perlin,volume}.rs`, `crates/pumpkin-world/src/generation/noise/router/{density_volume,chunk_density_function,chunk_noise_router}.rs`, `crates/pumpkin-world/src/generation/proto_chunk.rs`
  - Done: Precomputed X (`XAxisSample`) and Y (`YAxisSample`) axis tables once per volume call in `PerlinNoise::add_to_volume` and `SmearedPerlinNoise::add_to_volume`; added `DensityVolume::sub_volume` / `SubBox` + sub-volume hits in `Cache::sample_volume`; replaced linear `DensityBuffer` pool with O(1) power-of-two TLS buckets (`[Vec<Box<[f32]>>; 20]`); added `PooledFlatBlockMap` TLS recycling + sky-air skip + `density > 0` fast path + top-down inline 4-heightmap tracking in `ProtoChunk::populate_noise`.
  - **Measured:** `chunkgen.stage.noise` dropped **2.13×** in 1A (`64.0 -> 30.0 ms`) and **1.73×** in 1B (`2,130.9 -> 1,229.4 ms`).
- [x] **2.2 Mask-driven `RangeChoice` / `IntervalSelect` / `Binary` / `Lerp` 3D `SubBox` trimming & masked `InterpolatedNoiseSampler`**
  - Target: `crates/pumpkin-util/src/noise/perlin.rs`, `crates/pumpkin-world/src/generation/noise/router/density_function/{misc,math,noise}.rs`
  - Done: Implemented 3D `SubBox` bounding-box trimming, `Constant`/identity/sparse-point fast paths in `RangeChoice::sample_volume`, `IntervalSelect::sample_volume`, `Binary::sample_volume` (`Min`/`Max`/`Mul`/`Div`), and `Lerp::sample_volume`; added masked `SmearedPerlinNoise::add_to_volume_where` + per-column Y-bounds in `InterpolatedNoiseSampler::sample_volume` to skip `min_limit_noise` where `alpha == 1.0` and `max_limit_noise` where `alpha == 0.0`.
  - **Measured:** `chunkgen.noise.range_choice` dropped **2.53×** in 1A (`32.7 -> 12.9 ms`) and **1.74×** in 1B (`1,239.7 -> 710.8 ms`); `chunkgen.noise.interpolated_sampler` dropped **2.31×** in 1A (`13.4 -> 5.8 ms`) and **2.20×** in 1B (`423.0 -> 192.3 ms`).
- [x] **2.3 Lock-free shared `SurfaceHeightCache`, cached `WorldAquiferSampler`, & split `CompiledSurfaceRule` fast path**
  - Target: `crates/pumpkin-world/src/generation/noise/router/surface_height_sampler.rs`, `crates/pumpkin-world/src/generation/noise/{aquifer_sampler,mod}.rs`, `crates/pumpkin-world/src/generation/surface/{mod,rule}.rs`, `crates/pumpkin-world/src/generation/generator/mod.rs`, `crates/pumpkin-world/src/generation/{proto_chunk,carver/mod}.rs`
  - Done: Added dimension-wide lock-free 8×8-column `AtomicI32` tile cache (`SharedSurfaceHeightCache`) with 1-tile MRU fast path shared across noise, surface, carvers, and structure height sampling; boxed `AquiferSampler::Aquifer`, unpacked `positions: Vec<[i32; 3]>` + TLS buffer pool + per-`(x, scaled_y, z)` 12-neighbor distance cache in `WorldAquiferSampler`; pre-baked `NoiseThreshold` samplers and `VerticalGradient` splitters in `TerrainCache`; added per-chunk `CompiledSurfaceRule` split at `surface_min_y` (`above_root` / `below_root`) with O(1) skipped middle band (`y = 8..surface_min_y`) and tight `GradientBlockRule` fast path for bedrock/deepslate + coarse `5×16×5` convexity check for ore veins.
  - **Measured:** `chunkgen.noise.populate_aquifer` dropped **2.13×** in 1A (`30.0 -> 14.1 ms`, allocs `1.7 -> 0.19 MiB` = **9× less**) and **2.07×** in 1B (`864.8 -> 417.9 ms`); `chunkgen.stage.surface` dropped **2.03×** in 1A (`25.9 -> 12.7 ms`) and **1.68×** in 1B (`800.8 -> 475.7 ms`).
- [x] **2.4 Zero-alloc `JigsawPlacement` / `StructureTemplate`, cached `NoiseHeightSampler`, & stack-allocated `Features` pipeline**
  - Target: `crates/pumpkin-world/src/generation/structure/{height_sampler,template/{structure_template,cache},structures/{jigsaw,jigsaw_placement,end_city/mod,mansion/mod,ocean_ruin,shipwreck}}.rs`, `crates/pumpkin-world/src/generation/feature/{placed_features,features/{mod,ore,freeze_top_layer,tree/mod}}.rs`, `crates/pumpkin-world/src/generation/{feature_order,proto_chunk}.rs`
  - Done: Replaced `NoiseHeightSampler`'s per-column `ChunkNoiseGenerator` with persistent `ChunkNoiseRouter`, per-chunk cached `AquiferSampler`, shared `SharedSurfaceHeightCache`, and top-down early-exit scans; converted `PaletteEntry` and `JigsawBlock` strings/properties to `Cow<'static, ...>`, cached `static_meta` on `PoolElementKind::Single`, eliminated `TemplatePool::discover` string allocs, added single-flight `OnceLock` deduplication in `TemplateCache`, pooled `Placer` scratch `Vec`s, and made `do_expansion_hack` lazy; replaced `Box<dyn Iterator>` in `placed_features.rs` with zero-alloc `PlacementPositions` enum + `[u64; 4]` biome bitmask LUT (`DimensionFeatureTable` + `FEATURE_BIOME_MASKS`); pooled `OreFeature` bitset/buffer and `TreeFeature` `TreeScratch` (`[JavaBlockPosHashSet; 7]`); hoisted 17×17 neighbor structure scan out of the 50-structure × 11-step loop in `ProtoChunk::generate_features_and_structure`.
  - **Measured:** `chunkgen.stage.structure_refs` dropped **2.99× vs P1 / 4.42× vs Base** in 1B (`430.4 -> 291.3 -> 97.3 ms`) with allocations collapsing **72.2×** (`1,864,250 -> 25,835` allocs, `171.7 -> 67.6 MiB`); `chunkgen.stage.features` allocations dropped **3.3×** in 1A (`85,893 -> 25,972` allocs, `13.6 -> 4.4 MiB`) and **2.84×** in 1B (`1,762,149 -> 619,871` allocs, `173.6 -> 83.2 MiB`); all **97 vanilla worldgen/structure/noise parity tests pass 100%** with 0 clippy warnings.

---

## Phase 3: Starlight-Style Unified Flat-Array Lighting Engine

- [x] **3.1 Replace both worldgen `LightEngine` and `DynamicLightEngine` with unified Starlight engine**
  - Target: `crates/pumpkin-world/src/lighting/{engine,runtime}.rs`, `crates/pumpkin-world/src/chunk/{format/mod,palette}.rs`, `crates/pumpkin-world/src/generation/proto_chunk.rs`
  - Done: Replaced per-block `DashMap` + `RwLock` lookups with stack-backed `CacheBlockView` (worldgen) and lazy 5×5 `ChunkWindow` + single-active-chunk `LightGuardCache` (runtime, deadlock-free lock order + Drop-batched `dirty` marking). Rebuilt `SkyLightPropagator::convert_light` around an L2-resident `18 × active_h × 18` flat `u8` grid, direct downward sky rays, zero-division `u32` packed 15-level Dial's BFS, `min_lit_ly` underground `Empty(0)` skipping, and bulk `LightContainer::pack_from_strided_grid` uniform compaction (eliminating `LightContainer::fill(15)` 2 KiB waste). Rebuilt `BlockLightPropagator::propagate_light` around `ProtoChunk.emissive_sections_mask`, pooled TLS 4 KiB section slabs (`slabs` + `section_map`), zero-division `u64` packed Dial's BFS, opacity-before-slab-load solid rejection, and `LightContainer::pack_from_slab` on dirty slabs only.
  - **Measured:** `chunkgen.stage.lighting` dropped **1.95×–2.22×** per chunk (`516.5 -> 264.6 µs` in 1B, `505.0 -> 227.6 µs` in 3B, `541.1 -> 244.4 µs` in 4); `1A` wall hit a **new record 120.2 ms** (`1.46×` vs Base, `1.16×` vs P2) with **0/384 wasted sky sections**.
- [x] **3.2 Packed `u64`/`u32` flat queues + 1-byte zero-bounds-check `BlockStateId` light property LUT**
  - Target: `crates/pumpkin-world/src/lighting/{props,engine,runtime,mod}.rs`
  - Done: Built fixed 64 KiB `LIGHT_PROPS` (`(eff_opacity << 4) | luminance`) and `LIGHT_META` (`raw_opacity | can_occlude | is_solid_render | blocks_sky`) LUTs indexed directly by `BlockStateId::as_u16()` (zero bounds checks, ~28 KiB active L1d footprint), verified 100% across all `BlockStateId`s. Replaced `DynamicLightEngine`'s `SegQueue` heap nodes with TLS flat `Vec<u64>` packed `(dx, dz, y, level, skip_dir)` queues and reverse-direction pruning; fixed overhang horizontal sky-bleed regression.
  - **Measured:** Runtime lighting allocations dropped to **0 B** in 5A (`226.2 KiB -> 0 B`) and **8.1× less** in Scenario 4 (`308.4 -> 37.9 KiB`); `light.runtime_block_bfs` dropped **2.95×** (`31.4 -> 10.6 µs`) and `light.runtime_update` dropped **2.73×** in Scenario 4 (`63.3 -> 23.2 µs`).
- [x] **3.3 O(1) heightmap-backed sky visibility**
  - Target: `crates/pumpkin-world/src/lighting/runtime.rs`, `crates/pumpkin-world/src/chunk/palette.rs`
  - Done: Replaced `has_open_sky_above`'s up-to-384-block vertical column scan (`DashMap` + `RwLock` per Y) with O(1) `ChunkHeightmapType::WorldSurface` fast-accept + single-lock `BlockPalette::homogeneous()` section skip.
  - **Measured:** In 5A (1,000 TNT explosions, 7,538–10,021 removals), `light.runtime_has_open_sky` dropped from **32.12 ms -> ~0 ms**, `light.runtime_sky_bfs` dropped **61.45× per call / 77.5× total** (`40.32 -> 0.52 ms`, `0 B` alloc), `light.runtime_update` dropped **11.06× per call / 14.0× total** (`43.75 -> 3.13 ms`), and 5A p95 dropped to a **new record 30.68 mspt** (down from 66.13 mspt Base). In Scenario 4, `light.runtime_has_open_sky` dropped **13.48×** (`2.9 -> 0.2 µs`).

---

## Phase 4: Zero-Copy Broadcast Networking, `libdeflate`, Native AES-NI/VAES & Spatial `EntityTracker`

*(Fork note: 64 GB DDR4 target — RAM consumption is not constrained, so we keep `encoded_chunk_cache` retained up to 32,768 chunks, 1–2 MiB per-connection frame/decompress scratch buffers, and persistent `WorkerWireBufs` pools.)*

- [x] **4.1 Pre-framed, pre-compressed shared broadcast pipeline & 1-ns `translate_outgoing` bypass**
  - Target: `crates/pumpkin-protocol/src/java/packet_encoder.rs`, `crates/pumpkin-core/src/plugin/mod.rs`, `crates/pumpkin-core/src/net/java/{mod,chunk_data/v1_18}.rs`, `crates/pumpkin-core/src/net/chunk_sender.rs`, `crates/pumpkin-core/src/world/mod.rs`
  - Done: Exposed `PluginManager::event_bloom_arc()` (`Arc<AtomicU64>`) cached once per `JavaClient` in `OnceLock` (`can_bypass_packet_sent()`) to eliminate per-packet `ArcSwap` + `Weak<Server>::upgrade` atomic refcount contention; added `pre_frame_packet_into` (zero-TLS fast path for uncompressed / below-threshold packets) and `JavaClient::try_enqueue_pre_framed_wire_counted`; upgraded `World::broadcast_java_clients` to pre-frame once across recipients; added TLS `BLOCKS_AND_BIOMES_SCRATCH` in `v1_18.rs` and raised `encoded_chunk_cache` retention to 32,768 chunks.
  - **Measured:** `net.outbound.translate_outgoing` dropped **37.0×** in Sc.4 (`99.13 -> 2.68 ms`) and **105.6×** in 3B (`6.87 -> 0.07 ms`); `net.outbound.frame_batch` dropped **2.60×** (`73.12 -> 28.13 ms`); `player.chunk_encode_batch` heap dropped **1.79×** (`194.7 -> 109.0 MiB`).
- [x] **4.2 Hybrid native `libdeflate 1.26` decompression + `zlib-rs` compression codec**
  - Target: `crates/pumpkin-protocol/{build.rs,src/deflate.rs,src/java/{packet_encoder,packet_decoder}.rs}`
  - Done: Linked system `libdeflate 1.26` via `pkg-config` (automatic `flate2` fallback if absent) for single-shot exact-length `ZlibDecompressor::decompress_exact` while keeping `zlib-rs` AVX2 for `ZlibCompressor` (which real-chunk profiling showed is 29% faster than `libdeflate` at level 4).
  - **Measured:** Real 78 KiB chunk decompression hits **4,255.5 MiB/s** (`17.5 µs`); live `net.inbound.decompress` in Sc.4 dropped **2.20×** (`1,119.8 -> 508.3 ms`, `0 B` alloc).
- [x] **4.3 Hardware AES-NI + 8-Way VAES CFB-8 encryption/decryption**
  - Target: `crates/pumpkin-protocol/src/{crypto,lib,java/{packet_encoder,packet_decoder}}.rs`
  - Done: Built runtime-dispatched `Aes128Cfb8Enc` (register-resident 11-round-key inline AES-NI) and `Aes128Cfb8Dec` (8-way parallel VAES+AVX2 across 4 YMM registers, 4-way AES-NI fallback, `cfb8` fallback on non-`x86_64`), replacing `StreamDecryptor`'s 1-byte loop with full-slice SIMD decryption; verified byte-for-byte parity across arbitrary lengths and irregular streaming splits.
  - **Measured:** 32 KiB CFB-8 decryption jumped **5.88×** (`68.8 -> 404.4 MiB/s`); encryption jumped **1.29×–1.32×** (`68.3 -> 88.0 MiB/s`; Scenario 2 `encrypt_and_write` `6.40 -> 4.84 ms`).
- [x] **4.4 Chunk-indexed spatial `EntityTracker` + coalesced per-player wire buffers**
  - Target: `crates/pumpkin-core/src/world/entity_tracker.rs`
  - Done: Added `chunk_entities: DashMap<Vector2<i32>, Vec<Arc<TrackedEntity>>>` + `AtomicI64` packed `indexed_chunk` so `update_player_chunks` is O(entities in changed chunks) with zero `FxHashSet` allocation; replaced `seen_by` `FxHashMap<Uuid, _>` with contiguous `Vec<Arc<Player>>` + `AtomicU32` `viewer_count`; added lazy `flat_cache` and pooled `WorkerWireBufs` coalescing all mob movement/velocity/head-rot updates into **one** pre-framed `Bytes` flush per player per tick (eliminating cross-thread `suspended_batch` mutex contention).
  - **Measured:** Sc.4 `tracker.update_player_chunks` dropped **35.7×** (`243.8 -> 6.83 ms`, **299× fewer allocs** `731.9k -> 2.4k`); `tracker.send_changes` dropped **10.41×** (`400.5 -> 38.5 ms`); `world.entity_tracker` dropped **4.63×** (`6.25 -> 1.36 mspt`), cutting Sc.4 total **20.75 -> 12.31 mspt** (**2.48× vs Base**, wall **1,508 ms**).

---

## Phase 5: Lazy-Compacting `BlockPalette`, Region-Owned Chunks, Zero-DOM I/O & Alternate Current Redstone

- [x] **5.1 Lazy-tombstone `BlockPalette`, zero-copy `Homogeneous -> Hetero` & SWAR zero-alloc network packing**
  - Target: `crates/pumpkin-world/src/chunk/palette.rs`, `crates/pumpkin-core/src/net/java/chunk_data/v1_18.rs`
  - Done: Replaced `swap_remove` + 4,096-byte subchunk rescan with lazy tombstones (`live_entries: u16`) that recycle dead slots in-place (collapsing back to `Homogeneous(value)` in O(1) when `live_entries <= 1`); built `Homogeneous -> Hetero` directly via `alloc_zeroed_cube` + 2 entries (zero 8 KiB temp cube or double scan); added SWAR 4-bit / const-generic bit-packing with trailing-tombstone identity-remap bypass and direct zero-alloc `write_java_network` wired into `v1_18.rs`.
  - **Measured:** `BlockPalette::set (count->0)` dropped **95.0× vs P4 / 146.6× vs Base** (`806.1 -> 522.2 -> 5.5 ns/op`; `palette.swap_remove_rescan` in 5B **`1,170 -> 0`**); `Homogeneous -> Hetero` dropped **115×–120×** (`9,313 -> 77.6–81.2 ns/op`); Scenario 4 `block.palette_convert_network` dropped **`19.10 MiB / 24,882 allocs -> 0 B / 0 allocs`** (**1.34×** vs P4, **14.04×** vs Base `288.4 ms`).
- [x] **5.2 Pump binary default + exact-sized Pump serialization + Zero-DOM streaming Anvil reader/writer**
  - Target: `crates/pumpkin-world/src/chunk/format/{anvil_stream,mod}.rs`, `crates/pumpkin-config/src/chunk.rs`
  - Done: Confirmed `ChunkConfig::Pump` default and added exact pre-sizing (`pump_binary_size`) in `internal_to_pump_bytes` to eliminate all `Vec` reallocations; replaced DOM `Nbt::read` / `Nbt::write` in Anvil `internal_from_bytes` / `internal_to_bytes` with zero-DOM streaming `anvil_stream.rs` resolving block states via `Block::property_slots` arithmetic, unpacking `data` directly off big-endian `&[u8]` (`from_palette_and_packed_be_bytes`), and streaming Anvil NBT directly into one pre-sized `Vec<u8>` while preserving unknown root tags, custom data, and block entities.
  - **Measured:** `chunk_io.serialize_anvil` dropped **5.19× vs P4 / 6.60× vs Base** (`146.8 -> 115.4 -> 22.2 µs/ch`, **163× fewer allocs** `78,813 -> 483`); `chunk_io.deserialize_anvil` dropped **2.37× vs P4 / 4.24× vs Base** (`366.6 -> 205.1 -> 86.4 µs/ch`, **10.2× fewer allocs** `87,465 -> 8,571`); `chunk_io.serialize_pump` dropped **1.80×** (`6.5 -> 3.6 µs/ch`, **2.14× less heap**); Scenario 2 total wall dropped **1.47× vs P4 / 1.87× vs Base** (`48.6 -> 38.1 -> 26.0 ms`, **11.1× fewer allocs** `175.6k -> 15.8k`).
- [x] **5.3 Alternate Current redstone dust engine**
  - Target: `crates/pumpkin-core/src/block/blocks/redstone/{alternate_current,redstone_wire,mod}.rs`
  - Done: Replaced vanilla recursive dust propagation with pooled TLS Alternate Current single-pass directed power-graph solver (O(1) no-op fast path, strictly decreasing BFS + 15-level Dial's bucket propagation, asymmetric transparent step-up diode parity, single `NOTIFY_LISTENERS | UPDATE_KNOWN_SHAPE` commit per changed wire, observer shape dispatch, and deduplicated Manhattan ≤ 2 non-wire neighbor updates). Verified **59/59 built-in GameTests** (32 `redstone_*`, 13 `piston*`, 11 `hopper*`, 3 `observer*`) passing with 0 failures.
  - **Measured:** Sc.5B `block.redstone_wire_update` dropped **15.58× vs P4 / 15.07× vs Base** (`86.84 ms / 158,880 calls -> 5.57 ms / 20 calls` — **7,944× fewer wire updates**, 1 call per pulse!); `block.neighbor_update` dropped **19.96×** (`117.21 ms / 324,360 calls -> 5.87 ms / 4,590 calls`); `block.set_state` dropped **18.64×** (`163.95 -> 8.80 ms`); Scenario 5B total wall dropped **3.59× vs P4 / 3.69× vs Base** (`211.2 -> 205.7 -> 57.2 ms`, **2.05× less heap**).

---

## Phase Progress Log

*(Updated after each completed phase with real A/B `pumpkin-prof-suite` measurements.)*

- **Baseline** (`d2e008c16` + profiler instrumentation): total suite wall **30s**, recorded in table above.
- **Phase 0 Completed** (all 10 items `[x]`): total suite wall **13s (2.31× faster)**.

| Scenario | Baseline Avg / Max MSPT | Phase 0 Avg / Max MSPT | MSPT Gain | Baseline Heap | Phase 0 Heap | Heap Reduction |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **1B Worldgen (121 ch)** | 551.5 ms (`219.4 ch/s`) | 514.8 ms (`235.0 ch/s`) | **1.07×** | 468.1 MiB | 459.5 MiB | `sky_light` **5.2×** smaller |
| **2 Anvil Deser** | 366.6 µs/ch | 208.3 µs/ch | **1.76×** | 16.1 MiB | 16.1 MiB | `mimalloc` speedup |
| **3A 500 Passive** | 1.76 / 3.28 ms | **1.45 / 3.02 ms** | **1.21×** (`1.59×` CPU) | 115.3 MiB | 107.3 MiB | **80×** fewer ctx sw |
| **3B 500 Mixed AI** | 131.20 / 261.91 ms (100% >50ms) | **26.93 / 65.14 ms** (2% >50ms) | **4.87×** (`36.1×` brain) | 20,628 MiB | **2,234 MiB** | **-18.4 GiB (9.2× less)** |
| **3C 1,500 Crowd** | 21.90 / 25.15 ms | **18.94 / 22.70 ms** | **1.16×** | 486.5 MiB | **280.6 MiB** | **-206 MiB (1.73× less)** |
| **4 24 Bots + 300 Mobs** | 30.54 / 53.26 ms (1.2% >50ms) | **19.36 / 42.46 ms** (**0% >50ms**) | **1.58×** (`69.4×` compress!) | 6,181 MiB | **2,141 MiB** | **-4.04 GiB (2.89× less)** |
| **5A 1,000 TNT + 250 Mobs** | 18.26 / 163.22 ms (11.1% >50ms) | **14.52 / 109.33 ms** (6.7% >50ms) | **1.26× avg / 1.49× max** | 422.7 MiB | **276.7 MiB** | **-146 MiB (1.53× less)** |
| **5B Hoppers + Redstone** | 0.70 / 5.37 ms | **0.52 / 10.21 ms** | **1.35×** | 16.8 MiB | **14.6 MiB** | **0** Bedrock waste |
| **Peak / Final Live RSS** | 3,824 / 3,265 MiB | **2,523 / 1,583 MiB** | **-1.3 GiB / -51.5%** | — | — | — |

- **Phase 1 Completed** (all 5 items `[x]`): total suite wall **11s (2.73× faster than Baseline)**; `entity_index.rebuilds` = **0** across all entity scenarios; parallel ticking = **100%** in 3B, 4, and 5A.

| Scenario | Baseline Avg / P95 MSPT | Phase 0 Avg / P95 MSPT | Phase 1 Avg / P95 MSPT | P1 vs P0 | P1 vs Base | Phase 1 Heap (vs P0 / Base) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **3A 500 Passive** | 1.76 / 2.72 ms | 1.45 / 2.61 ms | **1.75 / 3.42 ms** | 0.83× *(barrier)* | 1.01× | **29.3 MiB** (**3.66×** / **3.94×** less) |
| **3B 500 Mixed AI** | 131.20 / 167.14 ms | 26.93 / 37.15 ms | **17.26 / 25.55 ms** | **1.56×** | **7.60×** | **1,586 MiB** (**1.41×** / **13.0×** less) |
| **3C 1,500 Crowd** | 21.90 / 24.14 ms | 18.94 / 21.82 ms | **12.15 / 13.87 ms** | **1.56×** | **1.80×** | **57.6 MiB** (**4.87×** / **8.45×** less) |
| **4 24 Bots + 300 Mobs** | 30.54 / 41.14 ms | 19.36 / 29.94 ms | **14.29 / 27.92 ms** | **1.35×** | **2.14×** | **1,737 MiB** (**1.23×** / **3.56×** less) |
| **5A 1,000 TNT + 250 Mobs** | 18.26 / 66.13 ms | 14.52 / 54.26 ms | **8.87 / 39.16 ms** | **1.64×** | **2.06×** | **140.8 MiB** (**1.97×** / **3.00×** less) |
| **5B Hoppers + Redstone** | 0.70 / 1.23 ms | 0.52 / 0.67 ms | **0.40 / 0.59 ms** | **1.32×** | **1.78×** | **16.0 MiB** (max spike **1.27 ms**) |

- **Phase 2 Completed** (all 4 items `[x]`): 100% vanilla worldgen parity verified (77 `pumpkin-world` parity/jigsaw + 15 structure/tree + 5 `pumpkin-util` noise tests passing, 0 clippy warnings across 5 crates).

| Scenario / Span | Baseline | Phase 1 | Phase 2 | P1 → P2 | Base → P2 | Phase 2 Heap / Allocs (vs P1) |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **1A Serial (16 ch) Wall** | 175.54 ms | 182.23 ms | **139.91 ms** *(133.0 repeat)* | **1.30×** *(1.37×)* | **1.25×** *(1.32×)* | **19.03 MiB** / **38.8k** (**3.38×** fewer allocs) |
| **1B Concurrent (121 ch) Wall** | 551.70 ms (`219 ch/s`) | 524.52 ms (`231 ch/s`) | **370.29 ms** (`327 ch/s`) | **1.42×** | **1.49×** | **265.8 MiB** / **686k** (**5.35×** fewer allocs!) |
| **1B Span CPU Total** | 4,192.8 ms | 4,074.0 ms | **2,659.1 ms** | **1.53×** | **1.58×** | **-193.8 MiB / -2.99M allocs** |
| ↳ `chunkgen.stage.noise` (1B) | 2,140.7 ms | 2,130.9 ms | **1,229.4 ms** | **1.73×** | **1.74×** | 10.2 MiB |
| ↳ `noise.range_choice` (1B) | 1,282.5 ms | 1,239.7 ms | **710.8 ms** | **1.74×** | **1.80×** | 24.2 MiB |
| ↳ `noise.interpolated_sampler` (1B) | 419.8 ms | 423.0 ms | **192.3 ms** | **2.20×** | **2.18×** | 0.1 MiB |
| ↳ `noise.populate_aquifer` (1B) | 865.9 ms | 864.8 ms | **417.9 ms** | **2.07×** | **2.07×** | 31.2 MiB (`1A`: **9×** less!) |
| ↳ `chunkgen.stage.surface` (1B) | 788.0 ms | 800.8 ms | **475.7 ms** | **1.68×** | **1.66×** | 5.0 MiB |
| ↳ `chunkgen.stage.structure_refs` (1B) | 430.4 ms | 291.3 ms | **97.3 ms** | **2.99×** | **4.42×** | **67.6 MiB** / **25.8k** (**72.2×** fewer allocs!) |
| ↳ `chunkgen.stage.features` (1B) | 469.5 ms | 454.7 ms | **457.8 ms** | 0.99× | 1.03× | **83.2 MiB** / **620k** (**2.84×** fewer allocs) |
| **3B 500 Mixed AI** *(live bg worldgen)* | 804 ch / 310.7M allocs | 868 ch / 12.26M allocs | **1,131 ch** (**1.30×** more) | **2.86×** fewer allocs | **72.4×** fewer allocs | **1,176 MiB** / **4.29M** (`21.5 mspt`, more bg chunks) |
| **4 24 Bots + 300 Mobs** *(live bg gen)* | 1,287 ch / 18.88M allocs | 680 ch / 11.00M allocs | **1,349 ch** (**1.98×** more!) | **2.54×** fewer allocs | **4.35×** fewer allocs | **1,486 MiB** / **4.34M** (`19.2 mspt`, **2×** bg chunks!) |

> **Next Bottleneck Revealed by Phase 2 Profile:** With pure terrain noise, aquifers, surface rules, and structure references slashed **1.7×–4.4×** (and `structure_refs` allocations down **72.2×**), the remaining top worldgen + live-server hotspots were worldgen lighting and runtime lighting.

- **Phase 3 Completed** (all 3 items `[x]`): 100% vanilla parity verified (54/54 `pumpkin-world` lighting + worldgen parity tests passing, including 4 new Starlight unit/async regressions; 0 clippy warnings across 5 crates; `0/384` wasted all-0xFF sky sections).

| Scenario / Lighting Span | Baseline | Phase 2 | Phase 3 | P2 → P3 (per-call) | Base → P3 | Heap / Notes |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **1A Serial (16 ch) Wall** | 175.5 ms | 139.9 ms | **120.2 ms** | **1.16×** | **1.46×** | **New record** (`133 ch/s` serial); `0/384` wasted sky secs |
| ↳ `chunkgen.stage.lighting` (1A) | 23.14 ms | 26.91 ms | **16.08 ms** | **1.67×** | **1.44×** | `light.worldgen_sky` **2.24×** (`3.8×` less heap) |
| **1B `chunkgen.stage.lighting`** (225 ch) | 112.24 ms (`499 µs`) | 116.21 ms (`517 µs`) | **59.53 ms (`265 µs`)** | **1.95×** | **1.89×** | `worldgen_sky` **2.08×**, `worldgen_block` **1.88×** |
| **3B `chunkgen.stage.lighting`** (1,323 ch) | 382.58 ms (`416 µs`) | 677.16 ms (`505 µs`) | **301.18 ms (`228 µs`)** | **2.22×** | **1.83×/ch** | `worldgen_sky` **2.33×**, `worldgen_block` **2.13×**; p95 **31.39 mspt** |
| **3C 1,500 Crowd Wall / MSPT** | 1,316.9 ms (`21.90`) | 866.0 ms (`14.39`) | **813.3 ms (`13.51`)** | **1.07×** | **1.62×** | **New record** (`p95 15.26 mspt`) |
| **4 `chunkgen.stage.lighting`** (1,697 ch) | 806.72 ms (`521 µs`) | 878.83 ms (`541 µs`) | **414.68 ms (`244 µs`)** | **2.21×** | **2.13×/ch** | `worldgen_sky` **2.31×** (**9.5×** less heap vs Base), `block` **2.15×** |
| **4 `light.runtime_update`** | 6.94 ms (`72.3 µs`) | 5.19 ms (`63.3 µs`) | **1.39 ms (`23.2 µs`)** | **2.73×** | **3.12×/call** | **8.1× less heap** (`308 -> 37.9 KiB`); `block_bfs` **2.95×**, `open_sky` **13.5×** |
| **5A `light.runtime_sky_bfs`** (TNT) | 39.17 ms (`4.2 µs`) | 40.32 ms (`4.2 µs`) | **0.52 ms (`0.07 µs`)** | **61.45×** | **60.8×/call** | **0 B alloc** (`226 KiB -> 0 B`); `open_sky` `32.12 -> 0 ms` |
| **5A `light.runtime_update`** (TNT) | 42.96 ms (`4.6 µs`) | 43.75 ms (`4.6 µs`) | **3.13 ms (`0.42 µs`)** | **11.06×** | **11.1×/call** | **0 B alloc**; 5A p95 **30.68 mspt** (down from 66.13 Base) |
| **5B `light.runtime_sky_bfs`** | 0.09 ms (`4.3 µs`) | 0.08 ms (`3.9 µs`) | **0.02 ms (`1.0 µs`)** | **3.98×** | **4.30×** | **0 B alloc** |

> **Next Bottleneck Revealed by Phase 3 Profile:** With worldgen & runtime lighting crushed **2×–61×**, the top live-multiplayer bottlenecks were networking, decompression, crypto, and `EntityTracker` broadcasts.

- **Phase 4 Completed** (all 4 items `[x]`): 171/171 tests pass (`27/27` `pumpkin-protocol` crypto/deflate/codec + `144/144` `pumpkin-core` net/chunk_sender/outgoing), 0 clippy warnings across all 6 crates; **all-time records across every live-server and worldgen scenario!**

| Scenario / Metric | Baseline | Phase 3 | Phase 4 | P3 → P4 | Base → P4 | Notes / Heap |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **4 24 Bots + 300 Mobs Wall** | 2,949.0 ms | 2,189.0 ms | **1,508.4 ms** | **1.45×** | **1.95×** | **All-time record**; heap `6,181 -> 1,157 MiB` (**5.34×** less) |
| **4 Avg / P95 MSPT** | 30.54 / 41.14 | 20.75 / 37.93 | **12.31 / 23.00** | **1.69×** | **2.48×** | `0%` >50ms; `entity_tracker` `6.25 -> 1.36 mspt` (**4.60×**) |
| ↳ `tracker.send_changes` (Sc.4) | 191.69 ms | 400.51 ms | **38.48 ms** | **10.41×** | **4.98×** | Pooled `WorkerWireBufs` coalesced 1 flush/player/tick |
| ↳ `tracker.update_player_chunks` | 341.80 ms | 243.79 ms | **6.83 ms** | **35.70×** | **50.0×** | **299× fewer allocs** (`731.9k -> 2.4k`) |
| ↳ `net.outbound.translate_outgoing` | 132.00 ms | 99.13 ms | **2.68 ms** | **36.99×** | **49.3×** | `747.7k -> 36.9k` calls (`3B`: **105.6×** faster) |
| ↳ `net.inbound.decompress` (Sc.4) | 1,348.2 ms | 1,119.8 ms | **508.3 ms** | **2.20×** | **2.65×** | Native `libdeflate 1.26` (**4,255 MiB/s**, `0 B` alloc) |
| ↳ `net.outbound.frame_batch` (Sc.4) | 7,565.8 ms | 73.12 ms | **28.13 ms** | **2.60×** | **269×** | Pre-framed broadcasts + coalesced tracker batches |
| **Sc.6 HW VAES-8x CFB8 Decrypt** | 68.8 MiB/s | 68.8 MiB/s | **404.4 MiB/s** | **5.88×** | **5.88×** | 4×YMM 8-way parallel VAES; encrypt **1.29×–1.32×** (`88 MiB/s`) |
| **3B 500 Mixed AI Avg / P95** | 131.20 / 167.1 | 21.76 / 31.39 | **19.22 / 26.66** | **1.13×** | **6.83×** | `update_player_chunks` **38.5×**, `send_changes` **3.48×** |
| **3C 1,500 Crowd Avg / P95** | 21.90 / 24.14 | 13.51 / 15.26 | **12.45 / 14.04** | **1.09×** | **1.76×** | **All-time record** (`750.5 ms` wall) |
| **1A / 1B Worldgen Wall** | 175.5 / 551.7 | 120.2 / 371.1 | **118.2 / 348.0** | **1.07×** | **1.59×** | **All-time records** (`348 ch/s` parallel) |
| **5A TNT / 5B Redstone MSPT** | 18.26 / 0.70 | 9.34 / 0.60 | **8.67 / 0.56** | **1.08×** | **2.11×** | **All-time records** (`5B p95: 0.69 mspt`) |

> **Final Phase (Phase 5) Targets:** Remaining isolated bottlenecks were `BlockPalette` (`522 ns` `swap_remove` full-section rescans & `9,313 ns` `Homogeneous -> Hetero` 8 KiB temp cube), Anvil NBT DOM serialization (`205 µs/ch` vs Pump binary `53 µs/ch`), and vanilla recursive redstone wire updates (`86.8 ms` / `158,880` calls in 5B -> **Alternate Current**).

- **Phase 5 Completed** (all 3 items `[x]` — **ALL 29/29 CHECKLIST ITEMS COMPLETE!**): 147/147 verification tests pass (`65/65` `pumpkin-world` chunk/palette/anvil/pump/converter + `5/5` lighting + `18/18` `pumpkin-core` redstone unit tests + **`59/59` real in-engine GameTests**: 32 `redstone_*`, 13 `*piston*`, 11 `*hopper*`, 3 `*observer*`), 0 clippy warnings across all 8 crates; total suite wall **10s (3.0× faster than Baseline 30s)**!

| Scenario / Phase 5 Metric | Baseline | Phase 4 | Phase 5 | P4 → P5 | Base → P5 | Notes / Heap |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **Sc.6 `BlockPalette::set` (count→0)** | 806.1 ns | 522.2 ns | **5.5 ns** | **95.0×** | **146.6×** | Lazy tombstones; `5B` rescans **`1,170 -> 0`** |
| **Sc.6 `BlockPalette::set` (Homo→Het)** | 8,684.8 ns | 9,313.0 ns | **77.6 ns** | **120.0×** | **111.9×** | Direct `alloc_zeroed` + 2 entries (zero 8 KiB cube) |
| **Sc.4 `palette.convert_network`** | 288.42 ms | 27.43 ms | **20.54 ms** | **1.34×** | **14.04×** | **0 B / 0 allocs** (was `192.2 MiB` Base / `19.1 MiB` P4) |
| **Sc.2 `chunk_io.serialize_anvil`** | 146.8 µs/ch | 115.4 µs/ch | **22.2 µs/ch** | **5.19×** | **6.60×** | **163× fewer allocs** (`78,813 -> 483`), `3.5×` less heap |
| **Sc.2 `chunk_io.deserialize_anvil`** | 366.6 µs/ch | 205.1 µs/ch | **86.4 µs/ch** | **2.37×** | **4.24×** | **10.2× fewer allocs** (`87,465 -> 8,571`), `3.2×` less heap |
| **Sc.2 `chunk_io.serialize_pump`** | 9.2 µs/ch | 6.5 µs/ch | **3.6 µs/ch** | **1.80×** | **2.55×** | Exact pre-sized buffer (`11.3 -> 5.3 MiB`, **2.14×** less) |
| **Sc.2 Chunk I/O + Net Encode Wall** | 48.6 ms | 38.1 ms | **26.0 ms** | **1.47×** | **1.87×** | **11.1× fewer allocs** (`175.6k -> 15.8k`), `2.04×` less heap |
| **Sc.5B `block.redstone_wire_update`** | 84.00 ms | 86.84 ms | **5.57 ms** | **15.58×** | **15.07×** | **`158,880 -> 20` calls (7,944× fewer — 1 per pulse!)** |
| **Sc.5B `block.neighbor_update`** | 114.59 ms | 117.21 ms | **5.87 ms** | **19.96×** | **19.51×** | **`324,360 -> 4,590` calls (70.7× fewer!)** |
| **Sc.5B Total Wall (800 Hop + Dust)** | 211.2 ms | 205.7 ms | **57.2 ms** | **3.59×** | **3.69×** | **All-time record**; heap `16.8 -> 8.2 MiB` (**2.05×** less) |
| **Sc.4 24 Bots + 300 Mobs MSPT / Wall** | 30.54 / 2,949 ms | 12.31 / 1,508 ms | **11.44 / 1,444 ms** | **1.08×** | **2.67×** | **All-time record** (`p95 20.91 mspt`; `10.89` best run) |
| **Sc.3C 1,500 Crowd MSPT / Wall** | 21.90 / 1,317 ms | 12.45 / 751 ms | **11.53 / 694 ms** | **1.08×** | **1.90×** | **All-time record** (`p95 12.58 mspt`, `8.8×` less heap) |
| **Sc.1B Concurrent Worldgen (121 ch)** | 551.7 ms (`219 ch/s`) | 348.0 ms (`348 ch/s`) | **334.0 ms (`362 ch/s`)** | **1.04×** | **1.65×** | **All-time record** (`5.33×` fewer allocs) |
| **Sc.5A 1,000 TNT + 250 Mobs MSPT** | 18.26 mspt | 8.67 mspt | **8.37 mspt** | **1.04×** | **2.18×** | **All-time record** (`772 ms` wall, `3.09×` less heap) |

---

## Phase 6 — Thread-Pool Consolidation, Hopper/BE Fast Path & Worldgen Feature Allocation Diet

- [x] **6.1 Thread-pool consolidation (`77 → 40` live OS threads on 16 cores; `3.22×` fewer involuntary context switches):**
  - Bounded Tokio multi-thread runtime workers to `(cpus / 4).clamp(2, 4)` (`4` on 16 cores instead of `16`) and `max_blocking_threads(16)` in `crates/pumpkin/src/main.rs` and `tools/pumpkin-prof-suite/src/main.rs`.
  - Bounded global Rayon pool to `(cpus / 8).clamp(2, 4)` (`2` threads) since `Server::tick` runs on `SHARED_SIMULATION_POOL` (`8` threads) and background compute/worldgen shares `SHARED_GENERATION_POOL` (`8` threads).
  - Exported `pumpkin_world::chunk_system::shared_generation_pool()` and unified `Server::compute_pool` onto it (removing the separate 4-thread `SHARED_COMPUTE_POOL`).
- [x] **6.2 Lithium-style Hopper, Block-Entity, Comparator & Random-Tick fast path:**
  - `HopperBlockEntity::tick`: decrements `cooldown_time` first and returns immediately when `> 0` (skips 7/8 of chunk/block reads); removed redundant `world.get_block_entity(&self.position)` self-lookup.
  - `HopperBlockEntity::suck_in_items`: single `world.get_block_and_state(pos_up)` lookup reused for both block-container and open-top item pickup; empty-entity-world short-circuit in `get_entity_container`, `suck_in_items`, and `EntityIndex::query_types`.
  - Added single-lock `Inventory::is_full()` and `Inventory::try_merge_stack()` (implemented on `HopperBlockEntity`, `ChestBlockEntity` via `impl_inventory_for_chest!`, and `DoubleInventory`); single-lock Hopper→Hopper fast path in `add_item` and zero-clone `one_item` move in `eject_items`.
  - Added `BlockEntity::needs_tick()` (`ChestBlockEntity` skips ticking when `!self.viewers.has_pending_update()` — `32,000 → 0` idle chest tick calls in Sc.5B); TLS-reused `TICK_BE_SCRATCH` buffers and serial BE tick below 1,024 active BEs (eliminating `16.69 ms` of Rayon `par_chunks(16)` barrier overhead).
  - Interior-chunk single-lock fast path for `World::update_neighbour_for_output_signal` & `flush_comparator_updates` (`17 → 1` `DashMap` lookup + 1 `RwLock::read` per dirty interior hopper/chest).
  - Fast vanilla-matching TLS LCG (`x = x * 3 + 1_013_904_223`) in `Level::get_tick_data`, cached `block_state_id` inside `RandomTickSample`, and zero-dispatch skip for empty scheduled tick slices.
- [x] **6.3 Worldgen `features` allocation diet + `[profile.release-native]`:**
  - Replaced `JavaBlockPosHashSet` `Vec<Vec<(i32, BlockPos)>>` (per-bucket heap `Vec`s truncated on every `clear()`) with a **flat intrusive singly-linked arena** (`head`/`tail` + contiguous `nodes` slab) preserving 100% OpenJDK `HashSet<BlockPos>` iteration & resize-split order with zero heap allocations on reuse.
  - Extended `TreeFeature` `TreeScratch` TLS buffers (`raw_foliage`, `log_positions`, `root_positions`, `foliage_positions`, `sorted_*`, `raw_decorations`, `decorations`) and updated all 11 foliage placers to append directly into `&mut Vec<BlockPos>` (eliminating ~10+ `Vec` allocations per tree).
  - Replaced `Vec<BlockDirection>` in `MultifaceGrowthFeature` (`glow_lichen`) with stack-allocated `DirBuf` (`[BlockDirection; 6]`), eliminating ~13 heap allocations per glow-lichen attempt.
  - Added stack-allocated fast path for single-box/non-full blocks in `FreezeTopLayerFeature::is_top_face_full`.
  - Added `[profile.release-native]` (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`) in `Cargo.toml` and documented the native Zen build command in `AGENTS.md`.

- **Phase 6 Completed** (all 3 items `[x]` — **32/32 CHECKLIST ITEMS COMPLETE!**): All verification tests pass (`47/47` `pumpkin-inventory`, `37/37` `pumpkin-world::generation::feature`, `47/47` `pumpkin-world::generation::proto_chunk_test` worldgen parity, `18/18` `pumpkin-core` redstone + hopper/chest unit tests, and **all 5 real in-engine GameTest suites**: `*hopper*`, `redstone_*`, `*piston*`, `*observer*`, `*chest*`), `cargo fmt --check` clean, `cargo clippy --all-targets` = **0 errors, 0 warnings** across all 5 touched crates.

| Scenario / Phase 6 Metric | Baseline | Phase 5 | Phase 6 | P5 → P6 | Base → P6 | Notes |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **Summed 9-Scenario Allocs** | 338.23M | 9.10M | **4.93M** | **1.85× fewer** | **68.54× fewer** | `-4.17M` more allocs eliminated in Phase 6 |
| **Summed 9-Scenario Heap** | 28,420.8 MiB | 2,786.6 MiB | **2,127.2 MiB** | **1.31× less** | **13.36× less** | `-659.4 MiB` more heap eliminated |
| **Peak Live OS Threads** | 77+ | 77 | **40** | **1.93× fewer** | **1.93× fewer** | `1A`: `33 → 7`, `1B`: `62 → 31`, `4/5B`: `77 → 40` |
| **Summed Involuntary Ctx Switches** | — | 253,539 | **78,832** | **3.22× fewer** | — | `3B`: `81.7k → 17.5k` (**4.68×**), `4`: `156.6k → 54.9k` (**2.85×**) |
| **Sc.1B Worldgen Allocs / Heap** | 3,669k / 1,100 MiB | 689.0k / 265.1 MiB | **119.2k / 191.7 MiB** | **5.78× fewer** | **30.8× fewer** | `1A` allocs `37.9k → 21.5k` (`1.76×`); ctx switches `3.52×` fewer |
| **Sc.4 24 Bots + 300 Mobs Wall / P95** | 2,949 ms / 41.14 mspt | 1,444 ms / 20.91 mspt | **1,370 ms / 18.38 mspt** | **1.05× / 1.14×** | **2.15× / 2.24×** | Allocs `3.23M → 1.48M` (**2.18×**), heap `1,127 → 781 MiB` (**1.44×**) |
| **Sc.3B 500 Mixed AI P95 / Allocs** | 167.1 mspt / 310.5M | 32.07 mspt / 4.51M | **28.67 mspt / 2.69M** | **1.12× / 1.67×** | **5.83× / 115×** | Heap `1,112 → 883 MiB` (`1.26×`), ctx switches **4.68× fewer** |
| **Sc.5B `world.block_entities_tick`** | 20.4 ms | 21.14 ms (`max 5.34 ms`) | **10.66 ms (`max 0.40 ms`)** | **1.98× (`13.3×` max)** | **1.91×** | `5B` avg MSPT `0.585 → 0.544 ms`; heap `8.21 → 5.27 MiB` (**1.56×**) |
| ↳ `minecraft:hopper` (64k calls) | 12.1 ms | 12.66 ms | **5.69 ms** | **2.22×** | **2.13×** | Cooldown fast-path skips 7/8 chunk reads + 1-lock merge |
| ↳ `minecraft:chest` (32k calls) | 1.2 ms | 1.22 ms | **0.00 ms (`0` calls)** | **∞** | **∞** | `needs_tick()` skips idle chests completely |
| ↳ `world.flush_comparators` | 3.7 ms | 3.68 ms | **2.17 ms** | **1.70×** | **1.71×** | Interior-chunk single-lock comparator scan (`17 → 1` lookup) |

> *Frequency note:* Phase 6 ran under `powersave` governor (~3.0 GHz vs Phase 5's ~3.6+ GHz boost, measurable on the untouched single-threaded `2_chunk_io_and_net_encode` control: `26.0 ms` in P5 vs `31.6 ms` in P6 = `1.215×` clock offset). Even at that 21.5% lower CPU clock, Phase 6 beat Phase 5 raw in `Sc.4` wall/p95, `Sc.3B` p95, and `Sc.5B` avg MSPT / hoppers / comparators, while cutting allocations **1.85×**, heap **1.31×**, threads **1.93×**, and involuntary context switches **3.22×**.

---

## Phase 7 — Unchained PunyPumpkin (Ripping Out Java Parity Taxes)

User-authorized strategic pivot: preserve **100% Java 26.3 wire compatibility** (verified live against Horizon's native Rust Vulkan client + `horizon-bots`) and fun, recognizable Minecraft gameplay while dropping slow 1-to-1 Java internal parity taxes.

- [x] **7.1 Worldgen Unchained (`crates/pumpkin-world/`):**
  - **Coarse `4×4×4` Final Density + `8×8×8` Interpolated Cells (`noise/mod.rs`, `chunk_noise_router.rs`, `chunk_density_function.rs`):** Evaluates `final_density_volume` on a chunk-aligned `4×4×4` grid (`5×97×5 = 2,425` samples vs `98,304` — `40.5×` fewer voxel evaluations) with seamless trilinear expansion, widens `Interpolated` wrappers to `8×8×8` (`2.8×` fewer corners, smoother ridges/caverns), and adds direct strided trilinear interpolation without temporary `1×1×1` block buffers.
  - **Fast Surface-Ocean + Dry Interconnected Caves + Deep Lava Lakes (`proto_chunk.rs`, `carver/mod.rs`):** Replaces `WorldAquiferSampler` (3×3×3 Voronoï + 3D noise) in Overworld with a 2-comparison top-down column pass (`!seen_solid && y < sea_level => WATER`, `seen_solid && y < -54 => LAVA`, else dry caves `AIR`), and skips `WorldAquiferSampler` in legacy carvers.
  - **Fast Overworld Biome-LUT Surface Builder (`proto_chunk.rs::build_surface_fast_overworld`):** Replaces per-voxel `CompiledSurfaceRule` trees, Xoroshiro gradients, and noise ore veins for Overworld (`STONE`, `sea_level=63`) with a direct biome LUT (deserts, striped terracotta badlands, snowy peaks, beaches, mycelium, podzol, oceans, mud, steep stone cliffs, high-altitude snowlines) + fast bit-hash deepslate/bedrock transitions (`chunkgen.stage.surface`: `~30×` faster, `76 µs/chunk`). Nether & End keep `CompiledSurfaceRule`.
  - **Fast Features (`freeze_top_layer.rs`, `tree/mod.rs`):** Early-outs warm biomes before Perlin `compute_temperature` in `FreezeTopLayerFeature`; replaces 7-bucket `JavaBlockPosHashSet` BFS in `TreeFeature::update_leaves_with_scratch` with single-pass direct Manhattan distance to nearest log (`1..=6`).
- [x] **7.2 Adaptive Simulation Fidelity, Crowd AI & Weighted A\* (`crates/pumpkin-core/`):**
  - **Distance-Based AI Throttling (DAB) (`mob/mod.rs`):** Keeps nearby (`<=24` blocks), hurt, burning, airborne, or mounted mobs at 20 Hz while throttling AI cadence progressively at `24..48` (10 Hz), `48..72` (5 Hz), and `>72` / 0 players (3.3 Hz).
  - **Adaptive World Tick Fidelity (`world/mod.rs`):** Distant grounded/unhurt mobs (`>56` blocks from all players) tick physics at 10 Hz; natural mob spawning runs at 10 Hz across a rotating `512`-chunk window (O(1) bounded MSPT on 5,000+ active-chunk worlds); clear-weather freeze sampling runs every 4th tick; `inhabited_time` credits `+20` once per second (`20×` fewer `DashMap` probes).
  - **Crowd Physics & Parallelism (`living.rs`, `world/mod.rs`):** Odd-tick throttle for mob-vs-mob `push_entities` + rotating `MAX_PUSH_NEIGHBORS = 8` cap (breaking `O(N^2)` crowd blowup while preserving cramming); intra-region `par_chunks(32)` Rayon dispatch when a single region holds `>= 64` non-exploding entities.
  - **Fast Weighted A\* Pathfinder (`pathfinder/mod.rs`):** Greedy-biased heuristic weight (`1.5 → 2.2`), `128`-node cap, and reusable `target_entries_buf`/`reached_targets_buf`.
- [x] **7.3 Fast Coalesced TNT & Explosions (`crates/pumpkin-core/src/world/explosion.rs`):**
  - Precomputed static `10×10×10` cube-shell unit-ray LUT (`488` rays vs `1,352`, step `0.45`, decay `0.3375`, zero `sqrt()`).
  - TLS-pooled `BlockCache::cells` and `FxHashSet<BlockPos>` (eliminating the `37 KiB`/blast heap storm).
  - Fast 5-point cross exposure (`calculate_exposure`, `~7×` fewer `clip()` raycasts) + same-tick overlapping 2×2×2 cell blast coalescing (`RECENT_BLASTS`) preserving full TNT-cannon knockback.
- [x] **7.4 Outbound Compression Threshold (`crates/pumpkin-config/src/networking/compression.rs`):**
  - Raised default compression threshold from `256 → 512 B` (keeping level `1` `zlib-rs`), avoiding zlib framing on small gameplay packets while staying 100% vanilla 26.3 wire-compatible.

- **Phase 7 Verification:** `cargo fmt --check` clean, `cargo clippy --all-targets` = **0 errors / 0 warnings** across all 6 crates, `6/6` `world::explosion::tests` passed, **all 4 real GameTest suites** (`*hopper*`, `redstone_*`, `*piston*`, `*observer*`) passed, and **live native Vulkan `horizon-client` E2E test** connected cleanly (`12 ms` boot, **637 chunks / 12,796 sections meshed in `1.10 s`**, `"error": null`).

### Head-to-Head vs Horizon Server (`horizon/tools/server_bench.py`, 16-core AMD Zen)

| Benchmark Pass (`horizon-bots`, VD=10, SimD=10, seed=12345) | Horizon Server (`nightly`) | PunyPumpkin Phase 6 | **PunyPumpkin Phase 7** | **P7 vs Horizon** | **P7 vs P6** |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **Pass A — 25 Mixed Bots (MSPT / P99)** | 12.18 / 20.32 ms | 5.29 / 8.79 ms | **4.00 / 7.84 ms** | **3.05× faster MSPT** | **1.32× faster** |
| ↳ Pass A — 25 Mixed Bots (CPU % / Join) | 79.21% / 92 ms | 49.33% / 22 ms | **36.96% / 22 ms** | **2.14× less CPU / 4.2× join** | **1.33× less CPU** |
| **Pass A — 50 Mixed Bots (MSPT / P99)** | 16.88 / 26.48 ms | 7.55 / 11.80 ms | **5.40 / 11.30 ms** | **3.13× faster MSPT** | **1.40× faster** |
| ↳ Pass A — 50 Mixed Bots (CPU % / Join) | 109.27% / 110 ms | 73.42% / 22 ms | **50.21% / 22 ms** | **2.18× less CPU / 5.0× join** | **1.46× less CPU** |
| **Pass B — 25 Full-Speed Explore (22 b/s) MSPT / P99** | 57.08 / 77.32 ms *(17.5 TPS)* | 27.99 / 47.00 ms *(20 TPS)* | **13.83 / 26.04 ms *(20.0 TPS)*** | **4.13× faster MSPT** | **2.02× faster** |
| ↳ Pass B — CPU % / New ch/s / Pull-backs | 553.4% / 580.9 / **3,558** | 484.2% / 869.2 / **0** | **288.1% / 872.8 / 0** *(0 waited)* | **1.92× less CPU, 1.50× terrain, 0 lag** | **1.68× less CPU** |

---

## Grand End-to-End Scorecard (Baseline `d2e008c16` → Phase 7 Unchained)

| Metric (All 9 Scenarios Summed) | Baseline | Phase 6 (Parity) | **Phase 7 (Unchained)** | Total Improvement |
| :--- | ---: | ---: | ---: | ---: |
| **Summed 9-Scenario Wall Time** | 20,288.5 ms *(30s suite)* | 5,895.3 ms | **4,533.8 ms** | **4.47× faster** (`1.30×` vs P6) |
| **Summed Heap Allocated** | 28,420.8 MiB (`27.8 GiB`) | 2,127.2 MiB (`2.08 GiB`) | **1,925.1 MiB (`1.88 GiB`)** | **14.8× less heap** (`-25.9 GiB`!) |
| **Summed Allocation Count** | 338,228,785 allocs | 4,934,726 allocs | **3,497,500 allocs** | **96.7× fewer allocs** (`-334.7M`!) |
| **Peak Process RSS** | 3,823.8 MiB | 2,406.6 MiB | **2,284.3 MiB** | **-1.50 GiB** (`-40.3%`) |
| **1A Worldgen Serial (16 ch)** | 175.5 ms (`91 ch/s`) | 141.2 ms (`113 ch/s`) | **111.9 ms (`143.2 ch/s`)** | **1.57× faster** (`surface` `~30×`) |
| **1B Worldgen Concurrent (121 ch)** | 551.7 ms (`219 ch/s`) | 381.0 ms (`318 ch/s`) | **291.5 ms (`415.5 ch/s`)** | **1.89× faster** (`258.6 ms` peak) |
| **3B 500 Mixed AI (Wall / Avg MSPT)** | 13,175 ms / ~130 mspt | 2,061 ms / 20.05 mspt | **1,611 ms / 15.47 mspt** | **8.18× faster** (`p95 22.66 mspt`) |
| **3C 1,500 Mob Crowd (Wall / Avg MSPT)** | 1,316.9 ms / 21.90 mspt | 750.7 ms / 12.48 mspt | **409.6 ms / 6.78 mspt** | **3.22× faster** (`max 10.32 mspt`!) |
| **4 24 Bots + 300 Mobs (Wall / Avg MSPT)** | 2,949 ms / 30.54 mspt | 1,370 ms / 10.82 mspt | **1,221 ms / 8.87 mspt** | **2.42× wall / 3.44× MSPT** (`p95 12.62`) |
| **5A 1,000 TNT + 250 Mobs (Wall / Avg MSPT)** | 1,676.9 ms / 18.26 mspt | 903.2 ms / 9.83 mspt | **564.4 ms / 6.09 mspt** | **2.97× wall / 3.00× MSPT** |
| **5B 800 Hoppers + Redstone (Avg MSPT)** | 0.70 mspt (`211.2 ms`) | 0.544 mspt (`62.2 ms`) | **0.51 mspt (`64.1 ms`)** | **3.29× wall / 7,944× fewer dust calls** |
| **2 Chunk I/O + Net Encode (Wall / Allocs)** | 48.6 ms / 176.2k | 31.6 ms / 15.8k | **30.1 ms / 15.8k** | **1.61× wall / 11.1× fewer allocs** |

---

## Phase 8: Titanic 1,024-Tall Continental Overworld (ReTerraForged / Guildmark Scale)
> **Goal:** Expand Overworld vertical build height by **2.67×** (`min_y = -64`, `height = 1024`, `max_y = 959`, 64 sections, `cloud_height = 560.33`) and replace vanilla's micro-biome noise with true Titanic multi-kilometer continents (`~8,200`-block landmasses + deep oceans), grand navigable meandering rivers (`55–200` blocks wide carving alluvial valleys to coastal estuaries), sweeping desert ergs, monumental 16-block stepped terracotta badlands massifs (`Y=140–330`), and soaring Himalayan alpine cordilleras piercing the `Y=560` cloud deck (`Y=500–673+`) — while staying **nearly 2× faster** than Phase 7's 384-tall Overworld. *(Nether and The End remain vanilla.)*

- [x] **8.1 Expanded 1,024-Block Overworld & Dynamic Heightmaps (`dimension.rs`, `dynamic_registry_manager.rs`, `chunk/mod.rs`, `format/{mod,anvil_stream}.rs`, `v1_18.rs`):**
  - Expanded `Dimension::OVERWORLD` (`height = 1024`, `logical_height = 1024`, `cloud_height = 560.33`) and synced the `minecraft:dimension_type` NBT registry entry sent during Java Configuration so Horizon & Java 26.3 clients accept 64-section Overworld chunks natively.
  - Upgraded `ChunkHeightmaps`, `Pump` v2 binary format, `anvil_stream.rs`, and `v1_18.rs` to dynamically pack `9`/`10`/`11`-bit heightmaps (`37`/`43`/`52` longs) matching each dimension's height without truncation.
- [x] **8.2 Pure-Rust Titanic Continental Generator (`crates/pumpkin-world/src/generation/continental.rs`):**
  - Self-contained `Send + Sync` `ContinentalTerrain` (`sample_column(x, z)`, `sample_cave_density(x, y, z)`, `surface_palette`, `badlands_strata_block`, `find_spawn_position`) — pure `(seed, x, z)` API ready for Horizon's far-LOD `LodSampler`.
  - `~8,200`-block continents, `~6,200`-block temperature & `~5,400`-block moisture realms, `1,350`-block smooth fertile heartlands, `1,050`-block desert dunes, `1,150`-block 16-block terraced terracotta badlands massifs (`Y=140–330`), `1,250`-block wooded highlands, and `5,400`-block eroded alpine cordilleras peaking at `Y=673+` above the `Y=560` clouds.
  - Clean slope-aware geology: lush grass across rolling foothills, `STONE`/`ANDESITE` cliffs at `slope >= 2.05`, alpine scree only above `Y=220`, snowcaps above `Y=285`, 2-block-thick tilted 16-band badlands strata.
- [x] **8.3 Zero-Alloc Overworld Wiring (`proto_chunk.rs`, `generator/mod.rs`, `structure/height_sampler.rs`, `world_info/mod.rs`):**
  - `populate_continental_biomes`, `populate_continental_noise` (TLS-pooled `4×4×4` 3D underground cave grid below `max_surface_y - 4`), and `build_surface_continental` (`18×18` cross-chunk slope grid, skipping vanilla `SurfaceHeightEstimateSampler`).
- **Phase 8 Verification & Benchmarks (`profiles_phase8_titanic`, `prof-fast`, 1,024-tall Overworld):**
  - **1A Worldgen Serial (16 × 64-section ch):** `111.91 ms` (P7 384-tall) → **`59.86 ms` (`3.73 ms/chunk`, `267.9 ch/s` single-threaded — `1.87×` faster than P7 despite 2.67× taller chunks!)**; `stage.noise = 507 µs/ch`, `stage.surface = 330 µs/ch (0.00 MiB alloc)`.
  - **1B Worldgen Concurrent (121 × 64-section ch):** `291.46 ms` (P7 384-tall) → **`260.87 ms` (`464 ch/s`)**.
  - **Wire Size (`zlib-rs` L1):** 64-section chunk compresses `168.7 KiB → 11.9 KiB` (`1,061 MiB/s`).
  - **Unit Tests:** `266/266` `pumpkin-world` tests pass (including `continental_macro_geography_invariants` verifying `max_y >= 480` and `fixed_seed_generates_vanilla_end_ship_chunk`).
  - **Live Vulkan `horizon-client` E2E (fresh 1,024-tall world, seed `12345678`):** `7 ms` server boot, spawned dry at `(-47.5, 65.0, -47.5)`, **637 chunks / `26,880` sections meshed in `1.02 s`**, `"error": null`.

---

## Phase 9: Real ReTerraForged 0.0.36 Pure-Rust Engine (Shared by PunyPumpkin & Horizon Client)
> **Goal:** Replace the approximate Phase 8 continental terrain with a faithful, zero-dependency pure-Rust port of the real **ReTerraForged 0.0.36** Overworld engine (`crates/pumpkin-reterraforged/`) compiled identically into both **PunyPumpkin** (server) and **Horizon Client** (`Vaspyyy/horizon-fork`, 256-512+ chunk Vulkan far-LODs) on our 1,024-tall Overworld.

- [x] **9.1 Shared Pure-Rust `pumpkin-reterraforged` Crate (`crates/pumpkin-reterraforged/`):**
  - **Noise Engine (`noise.rs`, `tables.rs`):** Exact `NoiseUtil` (`CELL_2D` 256-entry LUT, `GRAD_2D`, `GRAD_2D_24`, `hash2D`, `valCoord2D`), `Perlin`/`Perlin2`, `Simplex`/`Simplex2`, `PerlinRidge`, `Billow`, `Cubic`, `Worley`/`WorleyEdge`, `Steps`, `Terrace`, `AdvancedTerrace`, `PowerCurve`, `Boost`, `ErosionNoise` (5×5 steepest-descent ridge carving accelerated ~40× via bit-exact TLS grid cache), `DomainWarp`, `DirectionWarp`, `AddWarp`.
  - **Continents & Graph Rivers (`continent.rs`, `rivermap.rs`):** Exact `AdvancedContinentGenerator` (`MULTI_IMPROVED` warped Voronoi + perpendicular-bisector edges + double coastal cliff/bay shaping + `ContinentDistances::to_ocean`), `SimpleRiverGenerator` (radial root rivers + 3-depth alternating tributary forks with CCW overlap rejection + headwater `Lake`s + braided `Wetland`s + S-curve valleys/gorges + estuary mouth widening), backed by single-flight `OnceLock` `RiverCache`.
  - **Landforms & Climate (`terrain.rs`, `climate.rs`):** Exact `RegionModule`, `RegionSelector`, `RegionLerper`, `Blender` (`mountainShape` tectonic chains), all 13 `Populators` (`Steppe`, `Plains`, `Plateau`, `Hills1/2`, `Dales`, `Badlands`, `Torridonian`, `Mountains1/2/3`, `MountainChain`, `Volcano` with caldera inversion & `makeFancy` erosion), latitude `LegacyTemperature` + warped `LegacyMoisture` + continentality boost + pixel-exact 256×256 `biomes.png` Whittaker lookup (accelerated ~50× via bit-exact TLS Voronoi cell cache).
  - **Hydraulic Droplet Erosion Tiles & Strata (`tile.rs`, `strata.rs`):** 128×128 (+16-block border) `Tile` pipeline running `Erosion` (`135` droplets/chunk, radius-4 cone brush, SplitMix64 `FastRandom` seeded per world chunk including border chunks for seamless tile boundaries), `Smoothing`, `Steepness`, `BeachDetect`, `NoiseCorrection`, `SteepShores`, backed by a 64-shard single-flight `OnceLock` `TileCache`. Exact `StrataRule` (100 regional rock stacks), `ErodeFeature` cliff/scree/volcano surface rules, snowline erosion, and fast dry 3D caves.
- [x] **9.2 PunyPumpkin + Horizon Client Paired v2 Integration:**
  - Wired `pumpkin-reterraforged` into `crates/pumpkin-world/src/generation/{continental,proto_chunk}.rs` (`fill_chunk_columns` = 1 tile lookup per chunk) and bumped `punypumpkin:continental_lod` play handshake to `version = 2`.
  - Vendored 100% byte-identical `crates/pumpkin-reterraforged/src/` into Horizon Client (`/home/ransom/Projekte/horizon/crates/pumpkin-reterraforged/`) and updated `punypumpkin_lod.rs` (uses exact eroded tiles for `width <= 16` and fast un-tiled `sample_column_fast_lod` for coarse `width >= 32` far LODs). Updated Horizon Launcher's `PunyPumpkin` instance binary and cleared stale LOD cache.
- **Phase 9 Verification & Benchmarks (`prof-fast`, 1,024-tall Real ReTerraForged 0.0.36):**
  - **1B Worldgen Concurrent (121 × 64-section ch):** **`849.1 ms` (`142.5 ch/s`, `7.02 ms/ch` amortized)**; `stage.noise = 349 µs/ch`, `stage.surface = 99 µs/ch`; single-flight `OnceLock` cut biome-stage heap allocations **5.3×** (`173.1 → 32.4 MiB`).
  - **Wire Size (`zlib-rs` L4):** 64-section ReTerraForged chunk compresses **`165.1 KiB → 8.3 KiB` (`19.9×` ratio)**.
  - **4 Multiplayer 24 Bots + 300 Mobs:** **`8.32 mspt`** (`p95 13.31 mspt`, 683k packets / 1.36 GiB); **5B Hoppers/Redstone:** **`0.42 mspt`**.
  - **Clippy & Unit Tests:** `0` errors / `0` warnings across `pumpkin-reterraforged`, `pumpkin-world`, `pumpkin`; `267/267` `pumpkin-world` tests + `punypumpkin_lod` cross-repo parity pin (`(-48, -48) == 82`) pass.
  - **Live 256-Chunk Native Vulkan `horizon-client` E2E (seed `12345678`, port `25599`):** 60 full Vulkan world frames in **`0.839 s`**, `56` server chunks / `1,920` sections meshed alongside 256-chunk ReTerraForged far-LODs, spawned dry at `(-134.5, 94.0, 135.5)`, `"error": null`.
