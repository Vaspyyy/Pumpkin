#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI benchmark and profiling harness reports results to stdout/stderr"
)]

mod bot;

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aes::cipher::{BlockSizeUser, KeyIvInit};
use bytes::Bytes;
use crossbeam::atomic::AtomicCell;
use flate2::{Compress, Compression, FlushCompress};
use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_core::block::entities::chest::ChestBlockEntity;
use pumpkin_core::block::entities::hopper::HopperBlockEntity;
use pumpkin_core::data::VanillaData;
use pumpkin_core::entity::r#type::from_type;
use pumpkin_core::net::java::pending::PendingConnection;
use pumpkin_core::net::{PacketRateLimiter, java::chunk_data::CChunkData};
use pumpkin_core::serve_java_connection;
use pumpkin_core::server::Server;
use pumpkin_core::world::{BlockFlags, ExplosionInteraction, World};
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockStateId};
use pumpkin_nbt::{Nbt, NbtCompound, deserializer, tag::NbtTag};
use pumpkin_profiler::{ProfileConfig, ProfileReport, TrackingAllocator};
use pumpkin_protocol::ClientPacket;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::packet_encoder::TCPNetworkEncoder;
use pumpkin_protocol::packet::MultiVersionJavaPacket;
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::world_seed::Seed;
use pumpkin_util::{Difficulty, PermissionLvl};
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::chunk::format::LightContainer;
use pumpkin_world::chunk::palette::BlockPalette;
use pumpkin_world::chunk_system::{Chunk, StagedChunkEnum, generate_single_chunk};
use pumpkin_world::generation::get_world_gen;
use pumpkin_world::world::WorldPortalExt;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::bot::ProfBot;

#[global_allocator]
static GLOBAL_ALLOC: TrackingAllocator = TrackingAllocator;

struct StubPortal;
impl WorldPortalExt for StubPortal {
    fn can_place_at(
        &self,
        _block: &Block,
        _state: &pumpkin_data::BlockState,
        _block_accessor: &dyn pumpkin_world::world::BlockAccessor,
        _block_pos: &BlockPos,
    ) -> bool {
        true
    }
    fn mirror(
        &self,
        block: &Block,
        state_id: BlockStateId,
        mirror: pumpkin_data::Mirror,
    ) -> &'static pumpkin_data::BlockState {
        block.mirror(state_id, mirror)
    }
    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: pumpkin_data::Rotation,
    ) -> &'static pumpkin_data::BlockState {
        block.rotate(state_id, rotation)
    }
    fn spawn_mobs_for_chunk_generation(
        &self,
        _cache: &mut dyn pumpkin_world::generation::proto_chunk::GenerationCache,
        _biome: &'static pumpkin_data::chunk::Biome,
        _chunk_x: i32,
        _chunk_z: i32,
    ) {
    }
}

#[derive(Debug, Serialize)]
struct MicroBenchResult {
    name: String,
    category: String,
    ops: u64,
    ns_per_op: f64,
    ops_per_sec: f64,
    extra: String,
}

#[derive(Debug, Serialize)]
struct ScenarioOverview {
    name: String,
    description: String,
    wall_ms: f64,
    effective_cores: f64,
    avg_mspt: f64,
    p95_mspt: f64,
    max_mspt: f64,
    alloc_mb_per_sec: f64,
    allocs_per_sec: f64,
    peak_rss_mib: f64,
    threads: u64,
    involuntary_ctx_switches: u64,
    top_hotspots: Vec<(String, f64, f64, f64)>, // (span, self_pct, self_ms, alloc_mib)
    notes: String,
}

#[derive(Debug, Serialize)]
struct MasterSummary {
    logical_cpus: usize,
    scenarios: Vec<ScenarioOverview>,
    micro_benchmarks: Vec<MicroBenchResult>,
}

fn save_and_print(
    out_dir: &Path,
    name: &str,
    description: &str,
    notes: String,
    report: &ProfileReport,
) -> ScenarioOverview {
    println!("\n{}", pumpkin_profiler::to_terminal_summary(report));
    if !notes.is_empty() {
        println!("  [Scenario Notes] {notes}");
    }
    let scenario_dir = out_dir.join(name);
    if let Err(err) = pumpkin_profiler::write_report_bundle(report, &scenario_dir, name) {
        eprintln!("Warning: failed to write bundle for {name}: {err}");
    } else {
        println!("  -> Exported bundle to {}", scenario_dir.display());
    }
    let top_hotspots = report
        .flat_spans
        .iter()
        .take(10)
        .map(|s| {
            (
                s.name.clone(),
                s.self_pct,
                s.self_ns as f64 / 1_000_000.0,
                s.total_alloc_bytes as f64 / (1024.0 * 1024.0),
            )
        })
        .collect();
    ScenarioOverview {
        name: name.to_string(),
        description: description.to_string(),
        wall_ms: report.wall_duration_ms,
        effective_cores: report.process.effective_cores_used,
        avg_mspt: report.tick_summary.avg_mspt,
        p95_mspt: report.tick_summary.p95_mspt,
        max_mspt: report.tick_summary.max_mspt,
        alloc_mb_per_sec: report.alloc_rate_mb_per_sec,
        allocs_per_sec: report.allocs_per_sec,
        peak_rss_mib: report.process.peak_rss_bytes as f64 / (1024.0 * 1024.0),
        threads: report.process.thread_count,
        involuntary_ctx_switches: report.process.involuntary_ctxt_switches,
        top_hotspots,
        notes,
    }
}

async fn make_test_server(
    dir: &Path,
    enable_compression: bool,
    allow_nether_end: bool,
) -> Result<Arc<Server>, String> {
    let basic_config = BasicConfiguration {
        seed: Seed(42),
        default_level_name: dir.to_string_lossy().into_owned(),
        allow_nether: allow_nether_end,
        allow_end: allow_nether_end,
        allow_chat_reports: false,
        op_permission_level: PermissionLvl::Four,
        default_difficulty: Difficulty::Normal,
        ..Default::default()
    };
    let mut advanced_config = AdvancedConfiguration::default();
    advanced_config.networking.java.online_mode = false;
    advanced_config.networking.java.encryption = false;
    advanced_config.networking.java.compression.enabled = enable_compression;
    advanced_config.networking.java.compression.info.threshold = 256;
    advanced_config.networking.java.keep_alive_time = 600;
    advanced_config.networking.bedrock.enabled = false;
    advanced_config.networking.bedrock.online_mode = false;
    advanced_config.networking.bedrock.authentication.enabled = false;
    advanced_config.player_data.save_player_data = false;
    advanced_config.advancement.save_advancements = false;
    advanced_config.update_checker.enabled = false;
    advanced_config.plugins.enabled = false;

    Server::new(
        basic_config,
        advanced_config,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await
    .map_err(|e| format!("Server::new failed: {e}"))
}

fn spawn_listener(
    listener: TcpListener,
    server: Arc<Server>,
    cancel: CancellationToken,
    tasks: &TaskTracker,
) {
    let loop_tasks = tasks.clone();
    tasks.spawn(async move {
        let mut next_id = 1u64;
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, addr)) = accepted else { continue };
                    let _ = stream.set_nodelay(true);
                    let id = next_id;
                    next_id += 1;
                    let srv = server.clone();
                    loop_tasks.spawn(async move {
                        let limiter = PacketRateLimiter::from_config(
                            &srv.advanced_config.networking.java.packet_limiter,
                        );
                        let pending = PendingConnection::new(
                            stream,
                            addr,
                            id,
                            limiter,
                            Arc::downgrade(&srv),
                        );
                        serve_java_connection(srv, pending).await;
                    });
                }
            }
        }
    });
}

fn load_flat_arena(world: &Arc<World>, radius: i32, with_obstacles: bool) {
    let stone = Block::STONE.default_state.id;
    let grass = Block::GRASS_BLOCK.default_state.id;
    let oak_log = Block::OAK_LOG.default_state.id;

    {
        let mut active = world
            .active_chunks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = Arc::make_mut(&mut active);
        for cx in -radius..=radius {
            for cz in -radius..=radius {
                let chunk = ChunkData::empty_sync(cx, cz);
                // Populate flat floor directly into section without lighting cascade during setup
                let mut changes = Vec::with_capacity(256 * 2 + 16);
                for lx in 0..16usize {
                    for lz in 0..16usize {
                        changes.push((lx, 63, lz, stone));
                        changes.push((lx, 64, lz, grass));
                        if with_obstacles && (lx == 4 || lx == 11) && (lz == 4 || lz == 11) {
                            changes.push((lx, 65, lz, oak_log));
                            changes.push((lx, 66, lz, oak_log));
                        }
                    }
                }
                chunk.set_blocks_batch(changes);
                world
                    .level
                    .loaded_chunks
                    .insert(Vector2::new(cx, cz), chunk);
                active.insert(Vector2::new(cx, cz));
            }
        }
    }
    // Keep chunks active across update_active_chunks via forced_chunks
    let mut forced = world
        .forced_chunks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for cx in -radius..=radius {
        for cz in -radius..=radius {
            forced.insert(Vector2::new(cx, cz));
        }
    }
}

/// Scenario 1A + 1B: World Generation (single-thread stage breakdown + concurrent `GenerationSchedule`).
#[allow(clippy::too_many_lines)]
async fn run_worldgen(out_dir: &Path) -> Result<(ScenarioOverview, ScenarioOverview), String> {
    println!("\n>>> Running Scenario 1A: World Generation Stage Breakdown (16 chunks serial)...");
    let world_gen = get_world_gen(
        Seed(42),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
    );
    let portal = StubPortal;

    pumpkin_profiler::start_session(ProfileConfig {
        label: "1a_worldgen_stages".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 30_000,
        max_tick_history: 0,
    });
    let t0 = Instant::now();
    let mut uniform_full_sky_sections = 0usize;
    let mut total_sky_sections = 0usize;
    for cx in 0..4 {
        for cz in 0..4 {
            let chunk = generate_single_chunk(&world_gen, &portal, cx, cz, StagedChunkEnum::Full);
            if let Chunk::Level(data) = chunk {
                let light = data
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for sec in &light.sky_light {
                    total_sky_sections += 1;
                    if let LightContainer::Full(arr) = sec
                        && arr.iter().all(|&b| b == 0xFF)
                    {
                        uniform_full_sky_sections += 1;
                    }
                }
            }
        }
    }
    let elapsed = t0.elapsed();
    let report_1a = pumpkin_profiler::stop();
    let notes_1a = format!(
        "16 chunks generated in {:.1} ms ({:.2} ms/chunk, {:.1} chunks/s) | LightContainer::fill(15) bug: {uniform_full_sky_sections}/{total_sky_sections} sky sections stored as 2KiB Full all-0xFF ({:.1} KiB wasted/chunk)",
        elapsed.as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1000.0 / 16.0,
        16.0 / elapsed.as_secs_f64(),
        (uniform_full_sky_sections as f64 / 16.0) * 2.0
    );
    let ov_1a = save_and_print(
        out_dir,
        "1a_worldgen_stages",
        "16 Overworld chunks via generate_single_chunk (exact stage breakdown)",
        notes_1a,
        &report_1a,
    );

    println!(
        "\n>>> Running Scenario 1B: Concurrent GenerationSchedule (11x11 = 121 Overworld chunks)..."
    );
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server = make_test_server(dir.path(), false, false).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);

    let radius: i32 = 5; // 11x11 = 121 chunks
    let target_count = ((radius * 2 + 1) * (radius * 2 + 1)) as usize;
    let rx = world.level.chunk_listener.add_global_chunk_listener();

    pumpkin_profiler::start_session(ProfileConfig {
        label: "1b_worldgen_concurrent".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 40_000,
        max_tick_history: 0,
    });
    let t1 = Instant::now();
    {
        let mut loading = world
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket_level =
            pumpkin_world::chunk_system::ChunkLoading::FULL_CHUNK_LEVEL - radius as i8;
        loading.add_ticket(Vector2::new(0, 0), ticket_level);
        loading.send_change();
    };

    let mut received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(90);
    while received < target_count && Instant::now() < deadline {
        if let Ok((pos, _)) = rx.recv_timeout(Duration::from_millis(50))
            && pos.x.abs() <= radius
            && pos.y.abs() <= radius
        {
            received += 1;
        }
    }
    let gen_elapsed = t1.elapsed();
    let report_1b = pumpkin_profiler::stop();
    let notes_1b = format!(
        "Concurrent GenerationSchedule: {received}/{target_count} chunks in {:.1} ms ({:.1} chunks/sec, {:.2} ms/chunk amortized)",
        gen_elapsed.as_secs_f64() * 1000.0,
        received as f64 / gen_elapsed.as_secs_f64(),
        gen_elapsed.as_secs_f64() * 1000.0 / received.max(1) as f64
    );
    let ov_1b = save_and_print(
        out_dir,
        "1b_worldgen_concurrent",
        "121 Overworld chunks generated concurrently through Level + GenerationSchedule",
        notes_1b,
        &report_1b,
    );
    server.shutdown().await;
    Ok((ov_1a, ov_1b))
}

/// Scenario 2: Chunk Serialization (Anvil NBT, Pump Binary, Network `CChunkData` + Zlib + AES).
async fn run_chunk_io(out_dir: &Path) -> Result<ScenarioOverview, String> {
    println!(
        "\n>>> Running Scenario 2: Chunk Serialization, Compression & Network Encoding (32 chunks x 3 iters)..."
    );
    let world_gen = get_world_gen(
        Seed(42),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
    );
    let portal = StubPortal;
    let mut chunks: Vec<Arc<ChunkData>> = Vec::with_capacity(16);
    for cx in 0..4 {
        for cz in 0..4 {
            if let Chunk::Level(data) =
                generate_single_chunk(&world_gen, &portal, cx, cz, StagedChunkEnum::Full)
            {
                chunks.push(data);
            }
        }
    }

    pumpkin_profiler::start_session(ProfileConfig {
        label: "2_chunk_io_and_net_encode".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 30_000,
        max_tick_history: 0,
    });

    let mut total_anvil_raw = 0usize;
    let mut total_pump_raw = 0usize;
    let mut total_net_raw = 0usize;
    let mut total_net_framed = 0usize;

    let mut encoder = TCPNetworkEncoder::new(tokio::io::sink());
    encoder.set_compression((256, 4));
    let key = [0x42u8; 16];
    let _ = encoder.set_encryption(&key);

    for _ in 0..3 {
        for chunk in &chunks {
            let pos = Vector2::new(chunk.x, chunk.z);
            let anvil = chunk.internal_to_bytes();
            total_anvil_raw += anvil.len();
            let _ = black_box(ChunkData::internal_from_bytes(&anvil, pos));

            let pump = chunk.internal_to_pump_bytes();
            total_pump_raw += pump.len();
            let _ = black_box(ChunkData::internal_from_pump_bytes(&pump, pos));

            let mut net_buf = Vec::with_capacity(32 * 1024);
            let _ = net_buf.write_var_int(&VarInt(CChunkData::to_id(CURRENT_MC_VERSION)));
            let _ = CChunkData(chunk).write_packet_data(&mut net_buf, &CURRENT_MC_VERSION);
            total_net_raw += net_buf.len();

            let mut framed = Vec::new();
            let raw_bytes = Bytes::from(net_buf);
            let _ = encoder.frame_packet(&raw_bytes, &mut framed);
            total_net_framed += framed.len();
            let _ = encoder.write_frame(&mut framed).await;
        }
    }

    let report = pumpkin_profiler::stop();
    let count = (chunks.len() * 3) as f64;
    let notes = format!(
        "Avg per chunk: Anvil NBT {:.1} KiB | Pump binary {:.1} KiB | Net CChunkData raw {:.1} KiB -> Zlib L4 framed {:.1} KiB ({:.1}x ratio)",
        total_anvil_raw as f64 / count / 1024.0,
        total_pump_raw as f64 / count / 1024.0,
        total_net_raw as f64 / count / 1024.0,
        total_net_framed as f64 / count / 1024.0,
        total_net_raw as f64 / total_net_framed.max(1) as f64
    );
    Ok(save_and_print(
        out_dir,
        "2_chunk_io_and_net_encode",
        "Anvil NBT vs Pump binary ser/de + Network CChunkData + Zlib L4 + AES-128-CFB8",
        notes,
        &report,
    ))
}

/// Scenario 3A: 500 Passive Audited Mobs (Entity Islands Best Case).
async fn run_entities_audited(out_dir: &Path) -> Result<ScenarioOverview, String> {
    println!(
        "\n>>> Running Scenario 3A: 500 Audited Passive Mobs (Entity Islands Best Case, 100 ticks)..."
    );
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server = make_test_server(dir.path(), false, false).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    load_flat_arena(&world, 4, false);

    let types = [
        &EntityType::COW,
        &EntityType::PIG,
        &EntityType::SHEEP,
        &EntityType::CHICKEN,
    ];
    for i in 0..500usize {
        let gx = (i % 25) as f64 * 4.5 - 54.0;
        let gz = (i / 25) as f64 * 4.5 - 45.0;
        let entity = from_type(
            types[i % types.len()],
            Vector3::new(gx, 65.0, gz),
            &world,
            Uuid::new_v4(),
        );
        world.spawn_entity(entity);
    }

    // Warmup 10 ticks
    for _ in 0..10 {
        server.tick();
    }

    pumpkin_profiler::start_session(ProfileConfig {
        label: "3a_entities_500_audited".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 40_000,
        max_tick_history: 200,
    });
    for _ in 0..100 {
        server.tick_count.fetch_add(1, Ordering::Relaxed);
        server.tick();
    }
    let report = pumpkin_profiler::stop();
    let notes = format!(
        "500 audited passive mobs spread over 9x9 chunks | avg {:.2} mspt, p95 {:.2} mspt, max {:.2} mspt",
        report.tick_summary.avg_mspt, report.tick_summary.p95_mspt, report.tick_summary.max_mspt
    );
    let ov = save_and_print(
        out_dir,
        "3a_entities_500_audited",
        "500 passive audited mobs (cow/pig/sheep/chicken) exercising Entity Islands",
        notes,
        &report,
    );
    server.shutdown().await;
    Ok(ov)
}

/// Scenario 3B: 500 Mixed Hostile + Villager Mobs + Live Player Target (AI, Pathfinding, Brain, Islands Collapse).
async fn run_entities_mixed_ai(out_dir: &Path) -> Result<ScenarioOverview, String> {
    println!(
        "\n>>> Running Scenario 3B: 500 Mixed Hostile + Villager Mobs + Player Target (100 ticks)..."
    );
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server = make_test_server(dir.path(), false, false).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    load_flat_arena(&world, 4, true);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let cancel = CancellationToken::new();
    let tasks = TaskTracker::new();
    spawn_listener(listener, server.clone(), cancel.clone(), &tasks);

    let mut bot = ProfBot::connect_and_join(addr, "TargetPlayer", 4).await?;
    bot.move_to(Vector3::new(0.5, 65.0, 0.5)).await?;
    for _ in 0..5 {
        server.tick();
        bot.drain_some(Duration::from_millis(5)).await;
    }

    let types = [
        &EntityType::ZOMBIE,
        &EntityType::SKELETON,
        &EntityType::CREEPER,
        &EntityType::VILLAGER,
    ];
    for i in 0..500usize {
        let angle = (i as f64) * 0.43;
        let radius = 6.0 + (i % 20) as f64 * 2.2;
        let x = angle.cos() * radius;
        let z = angle.sin() * radius;
        let entity = from_type(
            types[i % types.len()],
            Vector3::new(x, 65.0, z),
            &world,
            Uuid::new_v4(),
        );
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().set_persistence_required();
        }
        world.spawn_entity(entity);
    }

    for _ in 0..10 {
        server.tick();
        bot.drain_some(Duration::from_millis(2)).await;
    }

    pumpkin_profiler::start_session(ProfileConfig {
        label: "3b_entities_500_mixed_ai".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 40_000,
        max_tick_history: 200,
    });
    for tick in 0..100usize {
        let t = tick as f64 * 0.15;
        let _ = bot
            .move_to(Vector3::new(t.cos() * 4.0, 65.0, t.sin() * 4.0))
            .await;
        server.tick_count.fetch_add(1, Ordering::Relaxed);
        server.tick();
        if tick % 5 == 0 {
            bot.drain_some(Duration::from_millis(1)).await;
        }
    }
    let report = pumpkin_profiler::stop();
    let notes = format!(
        "500 zombies/skeletons/creepers/villagers + live player | avg {:.2} mspt, p95 {:.2} mspt, max {:.2} mspt",
        report.tick_summary.avg_mspt, report.tick_summary.p95_mspt, report.tick_summary.max_mspt
    );
    let ov = save_and_print(
        out_dir,
        "3b_entities_500_mixed_ai",
        "500 zombies/skeletons/creepers/villagers with active target, pathfinding, strafing & Brain AI",
        notes,
        &report,
    );

    drop(bot);
    cancel.cancel();
    tasks.close();
    server.shutdown().await;
    Ok(ov)
}

/// Scenario 3C: 1,500 Dense Mob Farm Crowd (O(N^2) `push_entities`, scoreboard.lock, `AtomicCell`, `EntityIndex`).
async fn run_entities_crowd(out_dir: &Path) -> Result<ScenarioOverview, String> {
    println!("\n>>> Running Scenario 3C: 1,500 Dense Mob Farm Crowd (60 ticks)...");
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server = make_test_server(dir.path(), false, false).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    load_flat_arena(&world, 3, false);

    // Disable cramming damage so all 1,500 stay alive for the full benchmark
    {
        let mut info = (**world.level_info.load()).clone();
        info.game_rules.max_entity_cramming = 0;
        world.level_info.store(Arc::new(info));
    };

    let types = [&EntityType::COW, &EntityType::ZOMBIE, &EntityType::SHEEP];
    for i in 0..1500usize {
        let x = ((i % 24) as f64 - 12.0) * 0.65;
        let z = (((i / 24) % 24) as f64 - 12.0) * 0.65;
        let entity = from_type(
            types[i % types.len()],
            Vector3::new(x, 65.0, z),
            &world,
            Uuid::new_v4(),
        );
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().set_persistence_required();
        }
        world.spawn_entity(entity);
    }

    for _ in 0..5 {
        server.tick();
    }

    pumpkin_profiler::start_session(ProfileConfig {
        label: "3c_entities_1500_crowd".to_string(),
        track_allocations: true,
        record_trace_events: false,
        max_trace_events_per_thread: 0,
        max_tick_history: 100,
    });
    for _ in 0..60 {
        server.tick_count.fetch_add(1, Ordering::Relaxed);
        server.tick();
    }
    let report = pumpkin_profiler::stop();
    let notes = format!(
        "1,500 densely packed mobs | avg {:.2} mspt, p95 {:.2} mspt, max {:.2} mspt",
        report.tick_summary.avg_mspt, report.tick_summary.p95_mspt, report.tick_summary.max_mspt
    );
    let ov = save_and_print(
        out_dir,
        "3c_entities_1500_crowd",
        "1,500 densely packed mobs exposing O(N^2) push_entities, scoreboard lock, AtomicCell & EntityIndex",
        notes,
        &report,
    );
    server.shutdown().await;
    Ok(ov)
}

/// Scenario 4: 24 Concurrent Real TCP `HeadlessBots` + 300 Mobs with Compression Enabled.
#[allow(clippy::too_many_lines)]
async fn run_multiplayer_net(out_dir: &Path) -> Result<ScenarioOverview, String> {
    println!(
        "\n>>> Running Scenario 4: 24 Concurrent TCP Bots + 300 Mobs + Zlib Compression (80 ticks)..."
    );
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server = make_test_server(dir.path(), true, false).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    load_flat_arena(&world, 7, false); // 15x15 chunks preloaded

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let cancel = CancellationToken::new();
    let tasks = TaskTracker::new();
    spawn_listener(listener, server.clone(), cancel.clone(), &tasks);

    // Spawn 300 mobs across the arena
    let types = [
        &EntityType::COW,
        &EntityType::PIG,
        &EntityType::ZOMBIE,
        &EntityType::SHEEP,
    ];
    for i in 0..300usize {
        let gx = ((i % 20) as f64 - 10.0) * 5.0;
        let gz = ((i / 20) as f64 - 7.5) * 5.0;
        let entity = from_type(
            types[i % types.len()],
            Vector3::new(gx, 65.0, gz),
            &world,
            Uuid::new_v4(),
        );
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().set_persistence_required();
        }
        world.spawn_entity(entity);
    }

    // Connect 24 bots concurrently
    let mut join_handles = Vec::with_capacity(24);
    for idx in 0..24usize {
        let name = format!("ProfBot{idx:02}");
        join_handles.push(tokio::spawn(async move {
            ProfBot::connect_and_join(addr, &name, 6).await
        }));
    }
    let mut bots = Vec::with_capacity(24);
    for h in join_handles {
        let bot = h.await.map_err(|e| e.to_string())??;
        bots.push(bot);
    }

    // Spawn background drain/move tasks per bot so TCP buffers never stall the server
    let bot_stop = CancellationToken::new();
    let total_rx_packets = Arc::new(AtomicU64::new(0));
    let total_rx_bytes = Arc::new(AtomicU64::new(0));
    let mut bot_tasks = Vec::with_capacity(bots.len());
    for (idx, mut bot) in bots.into_iter().enumerate() {
        let stop = bot_stop.clone();
        let rx_pkts = total_rx_packets.clone();
        let rx_bytes = total_rx_bytes.clone();
        bot_tasks.push(tokio::spawn(async move {
            let mut step = 0u64;
            let base_angle = (idx as f64) * (std::f64::consts::TAU / 24.0);
            while !stop.is_cancelled() {
                bot.drain_some(Duration::from_millis(8)).await;
                step += 1;
                let angle = base_angle + (step as f64) * 0.08;
                let r = 8.0 + (idx % 6) as f64 * 6.0;
                let _ = bot
                    .move_to(Vector3::new(angle.cos() * r, 65.0, angle.sin() * r))
                    .await;
            }
            rx_pkts.fetch_add(bot.packets_received, Ordering::Relaxed);
            rx_bytes.fetch_add(bot.bytes_received, Ordering::Relaxed);
        }));
    }

    // Brief warmup
    for _ in 0..10 {
        server.tick();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    pumpkin_profiler::start_session(ProfileConfig {
        label: "4_multiplayer_24bots_300mobs".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 30_000,
        max_tick_history: 150,
    });
    for tick in 0..80usize {
        server.tick_count.fetch_add(1, Ordering::Relaxed);
        server.tick();
        // Periodically mutate a small patch of blocks to exercise flush_block_updates fan-out
        if tick % 4 == 0 {
            let state = if tick % 8 == 0 {
                Block::GOLD_BLOCK.default_state.id
            } else {
                Block::IRON_BLOCK.default_state.id
            };
            for x in -2..=2 {
                for z in -2..=2 {
                    world.set_block_state(&BlockPos::new(x, 64, z), state, BlockFlags::NOTIFY_ALL);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let report = pumpkin_profiler::stop();

    bot_stop.cancel();
    for t in bot_tasks {
        let _ = t.await;
    }
    let rx_pkts = total_rx_packets.load(Ordering::Relaxed);
    let rx_mib = total_rx_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let notes = format!(
        "24 TCP bots (VD=6, Zlib L4) + 300 mobs | avg {:.2} mspt, p95 {:.2} mspt | Bots received {rx_pkts} pkts ({rx_mib:.1} MiB)",
        report.tick_summary.avg_mspt, report.tick_summary.p95_mspt
    );
    let ov = save_and_print(
        out_dir,
        "4_multiplayer_24bots_300mobs",
        "24 real TCP clients streaming compressed chunks + moving + 300 mobs",
        notes,
        &report,
    );

    cancel.cancel();
    tasks.close();
    server.shutdown().await;
    Ok(ov)
}

/// Scenario 5A/5B/5C: TNT + Mobs, 1000 Hoppers + Redstone Dust Pulse, High Random Tick Speed.
#[allow(clippy::too_many_lines)]
async fn run_world_mutations(
    out_dir: &Path,
) -> Result<(ScenarioOverview, ScenarioOverview), String> {
    // --- 5A: TNT Explosion Chain + 250 Nearby Mobs ---
    println!("\n>>> Running Scenario 5A: TNT Chain Reaction (10x10x10 = 1,000 TNT) + 250 Mobs...");
    let dir_a = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server_a = make_test_server(dir_a.path(), false, false).await?;
    let world_a = server_a.get_world_from_dimension(&Dimension::OVERWORLD);
    load_flat_arena(&world_a, 4, false);

    let tnt = Block::TNT.default_state.id;
    for x in -5..5 {
        for y in 65..75 {
            for z in -5..5 {
                world_a.set_block_state(&BlockPos::new(x, y, z), tnt, BlockFlags::NOTIFY_LISTENERS);
            }
        }
    }
    world_a.flush_block_updates();

    for i in 0..250usize {
        let angle = i as f64 * 0.27;
        let r = 20.0 + (i % 15) as f64 * 2.0;
        let entity = from_type(
            &EntityType::ZOMBIE,
            Vector3::new(angle.cos() * r, 65.0, angle.sin() * r),
            &world_a,
            Uuid::new_v4(),
        );
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().set_persistence_required();
        }
        world_a.spawn_entity(entity);
    }

    pumpkin_profiler::start_session(ProfileConfig {
        label: "5a_tnt_1000_with_250_mobs".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 40_000,
        max_tick_history: 200,
    });
    world_a.explode(Vector3::new(0.5, 70.5, 0.5), 4.0, ExplosionInteraction::Tnt);
    for _ in 0..90 {
        server_a.tick_count.fetch_add(1, Ordering::Relaxed);
        server_a.tick();
    }
    let report_5a = pumpkin_profiler::stop();
    let notes_5a = format!(
        "1,000 TNT cube chain reaction + 250 zombies | avg {:.2} mspt, p95 {:.2} mspt, max {:.2} mspt",
        report_5a.tick_summary.avg_mspt,
        report_5a.tick_summary.p95_mspt,
        report_5a.tick_summary.max_mspt
    );
    let ov_5a = save_and_print(
        out_dir,
        "5a_tnt_1000_with_250_mobs",
        "1,000 TNT chain reaction with 250 nearby mobs (exposes nav invalidation, lighting, palette rescans)",
        notes_5a,
        &report_5a,
    );
    server_a.shutdown().await;

    // --- 5B: 800 Active Hoppers + 400 Chests + Redstone Dust Pulse + Random Ticks (RTS=30) ---
    println!(
        "\n>>> Running Scenario 5B: 800 Hoppers + 400 Chests + Redstone Grid + Random Ticks (RTS=30, 80 ticks)..."
    );
    let dir_b = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server_b = make_test_server(dir_b.path(), false, false).await?;
    let world_b = server_b.get_world_from_dimension(&Dimension::OVERWORLD);
    load_flat_arena(&world_b, 5, false); // 11x11 = 121 chunks

    // Raise random_tick_speed to 30
    {
        let mut info = (**world_b.level_info.load()).clone();
        info.game_rules.random_tick_speed = 30;
        world_b.level_info.store(Arc::new(info));
    };

    // Place 400 chest + 2-hopper stacks (800 hoppers total, seeded with items so they actually transfer)
    let hopper_state = Block::HOPPER.default_state.id;
    let chest_state = Block::CHEST.default_state.id;
    for i in 0..400i32 {
        let x = (i % 20) * 2 - 20;
        let z = (i / 20) * 2 - 20;
        let p_chest = BlockPos::new(x, 65, z);
        let p_hop1 = BlockPos::new(x, 66, z);
        let p_hop2 = BlockPos::new(x, 67, z);
        world_b.set_block_state(&p_chest, chest_state, BlockFlags::NOTIFY_LISTENERS);
        world_b.set_block_state(&p_hop1, hopper_state, BlockFlags::NOTIFY_LISTENERS);
        world_b.set_block_state(&p_hop2, hopper_state, BlockFlags::NOTIFY_LISTENERS);
        let chest = Arc::new(ChestBlockEntity::new(p_chest));
        let hop1 = Arc::new(HopperBlockEntity::new(p_hop1));
        let hop2 = Arc::new(HopperBlockEntity::new(p_hop2));
        {
            let mut items = hop2
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items[0] = ItemStack::new(64, &Item::COBBLESTONE);
        };
        world_b.add_block_entity(chest);
        world_b.add_block_entity(hop1);
        world_b.add_block_entity(hop2);
    }

    // Place a 16x16 redstone dust grid at y=65 offset to x=30..46, z=-8..8
    let wire_state = Block::REDSTONE_WIRE.default_state.id;
    for x in 30..46 {
        for z in -8..8 {
            world_b.set_block_state(&BlockPos::new(x, 65, z), wire_state, BlockFlags::NOTIFY_ALL);
        }
    }
    // Place wheat crops across chunks for active random ticks
    let wheat_state = Block::WHEAT.default_state.id;
    let farmland_state = Block::FARMLAND.default_state.id;
    for cx in -4..=4 {
        for cz in -4..=4 {
            for lx in (0..16).step_by(2) {
                for lz in (0..16).step_by(2) {
                    let wx = cx * 16 + lx;
                    let wz = cz * 16 + lz;
                    if (-24..=50).contains(&wx) && (-24..=24).contains(&wz) {
                        continue;
                    }
                    world_b.set_block_state(
                        &BlockPos::new(wx, 64, wz),
                        farmland_state,
                        BlockFlags::NOTIFY_LISTENERS,
                    );
                    world_b.set_block_state(
                        &BlockPos::new(wx, 65, wz),
                        wheat_state,
                        BlockFlags::NOTIFY_LISTENERS,
                    );
                }
            }
        }
    }
    world_b.flush_block_updates();

    let redstone_block = Block::REDSTONE_BLOCK.default_state.id;
    let air = Block::AIR.default_state.id;
    let pulse_pos = BlockPos::new(29, 65, 0);

    pumpkin_profiler::start_session(ProfileConfig {
        label: "5b_hoppers_redstone_randomticks".to_string(),
        track_allocations: true,
        record_trace_events: true,
        max_trace_events_per_thread: 40_000,
        max_tick_history: 150,
    });
    for tick in 0..80usize {
        if tick % 4 == 0 {
            let state = if (tick / 4) % 2 == 0 {
                redstone_block
            } else {
                air
            };
            world_b.set_block_state(&pulse_pos, state, BlockFlags::NOTIFY_ALL);
        }
        server_b.tick_count.fetch_add(1, Ordering::Relaxed);
        server_b.tick();
    }
    let report_5b = pumpkin_profiler::stop();
    let notes_5b = format!(
        "800 hoppers + 400 chests + 256-dust redstone pulse + RTS=30 over 121 chunks | avg {:.2} mspt, p95 {:.2} mspt, max {:.2} mspt",
        report_5b.tick_summary.avg_mspt,
        report_5b.tick_summary.p95_mspt,
        report_5b.tick_summary.max_mspt
    );
    let ov_5b = save_and_print(
        out_dir,
        "5b_hoppers_redstone_randomticks",
        "800 hoppers + 400 chests + 256-dust redstone grid pulse + randomTickSpeed=30",
        notes_5b,
        &report_5b,
    );
    server_b.shutdown().await;

    Ok((ov_5a, ov_5b))
}

/// Scenario 6: Nanosecond-granularity micro-benchmarks proving what's fast vs what's slow.
#[expect(clippy::too_many_lines)]
fn run_micro_benchmarks() -> Vec<MicroBenchResult> {
    println!("\n>>> Running Scenario 6: Micro-Benchmark Isolation Suite (ns/op)...");
    let mut results = Vec::new();
    let mut record = |name: &str, category: &str, ops: u64, dur: Duration, extra: String| {
        let ns = dur.as_nanos() as f64 / ops.max(1) as f64;
        let ops_s = ops as f64 / dur.as_secs_f64().max(1e-9);
        println!("  [{category:<12}] {name:<44} {ns:9.1} ns/op  ({ops_s:>10.0} ops/s)  {extra}");
        results.push(MicroBenchResult {
            name: name.to_string(),
            category: category.to_string(),
            ops,
            ns_per_op: ns,
            ops_per_sec: ops_s,
            extra,
        });
    };

    // 1. AtomicCell<BoundingBox> (48B global 67-seqlock) vs AtomicCell<Vector3<f64>> (24B) vs plain AtomicU64
    let bb = BoundingBox::new(Vector3::new(0.0, 64.0, 0.0), Vector3::new(0.6, 65.8, 0.6));
    let cell_bb = AtomicCell::new(bb);
    let cell_vec = AtomicCell::new(Vector3::new(1.0f64, 64.0, 2.0));
    let plain_u64 = AtomicU64::new(42);
    let n = 1_000_000u64;

    let t = Instant::now();
    for _ in 0..n {
        black_box(plain_u64.load(Ordering::Relaxed));
    }
    record(
        "AtomicU64::load (1 thread)",
        "Atomics",
        n,
        t.elapsed(),
        "lock-free 8B".into(),
    );

    let t = Instant::now();
    for _ in 0..n {
        black_box(cell_vec.load());
    }
    record(
        "AtomicCell<Vector3<f64>>::load (1 thread)",
        "Atomics",
        n,
        t.elapsed(),
        format!(
            "is_lock_free={}",
            AtomicCell::<Vector3<f64>>::is_lock_free()
        ),
    );

    let t = Instant::now();
    for _ in 0..n {
        black_box(cell_bb.load());
    }
    record(
        "AtomicCell<BoundingBox>::load (1 thread)",
        "Atomics",
        n,
        t.elapsed(),
        format!("is_lock_free={}", AtomicCell::<BoundingBox>::is_lock_free()),
    );

    // 8-thread contention on 512 AtomicCell<BoundingBox> (collides on crossbeam's 67 global seqlocks!)
    let cells: Arc<Vec<AtomicCell<BoundingBox>>> =
        Arc::new((0..512).map(|_| AtomicCell::new(bb)).collect());
    let per_thread = 250_000u64;
    let t = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..8usize {
            let c = cells.clone();
            s.spawn(move || {
                for i in 0..per_thread {
                    let idx = ((i as usize) + tid * 13) & 511;
                    if i.is_multiple_of(8) {
                        c[idx].store(bb);
                    } else {
                        black_box(c[idx].load());
                    }
                }
            });
        }
    });
    record(
        "AtomicCell<BoundingBox> 8-thread mixed R/W",
        "Atomics",
        per_thread * 8,
        t.elapsed(),
        "global 67-seqlock table contention".into(),
    );

    let atomics: Arc<Vec<[AtomicU64; 6]>> = Arc::new(
        (0..512)
            .map(|_| std::array::from_fn(|_| AtomicU64::new(0)))
            .collect(),
    );
    let t = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..8usize {
            let a = atomics.clone();
            s.spawn(move || {
                for i in 0..per_thread {
                    let idx = ((i as usize) + tid * 13) & 511;
                    if i.is_multiple_of(8) {
                        for cell in &a[idx] {
                            cell.store(i, Ordering::Relaxed);
                        }
                    } else {
                        let mut sum = 0u64;
                        for cell in &a[idx] {
                            sum = sum.wrapping_add(cell.load(Ordering::Relaxed));
                        }
                        black_box(sum);
                    }
                }
            });
        }
    });
    record(
        "[AtomicU64; 6] 8-thread mixed R/W",
        "Atomics",
        per_thread * 8,
        t.elapsed(),
        "true lock-free 48B equivalent".into(),
    );

    // 2. BlockPalette::get / set / swap_remove rescan / homo->hetero / convert_network
    let mut pal = BlockPalette::Homogeneous(Block::AIR.default_state.id);
    pal.set(0, 0, 0, Block::STONE.default_state.id);
    pal.set(1, 0, 0, Block::DIRT.default_state.id);
    pal.set(2, 0, 0, Block::GRASS_BLOCK.default_state.id);

    let t = Instant::now();
    for i in 0..1_000_000u64 {
        let x = (i & 15) as usize;
        let z = ((i >> 4) & 15) as usize;
        black_box(pal.get(x, 0, z));
    }
    record(
        "BlockPalette::get (Indexed)",
        "Palette",
        1_000_000,
        t.elapsed(),
        "fast O(1) lookup".into(),
    );

    let stone = Block::STONE.default_state.id;
    let dirt = Block::DIRT.default_state.id;
    let gold = Block::GOLD_BLOCK.default_state.id;
    // Normal set (state remains in palette, count never hits 0)
    pal.set(3, 0, 0, stone);
    pal.set(4, 0, 0, dirt);
    let t = Instant::now();
    for i in 0..200_000u64 {
        pal.set(5, 0, 0, if i & 1 == 0 { stone } else { dirt });
    }
    record(
        "BlockPalette::set (existing state)",
        "Palette",
        200_000,
        t.elapsed(),
        "linear palette scan".into(),
    );

    // Trigger swap_remove 4096-element rescan every iteration!
    let t = Instant::now();
    for i in 0..50_000u64 {
        pal.set(6, 0, 0, if i & 1 == 0 { gold } else { stone });
    }
    record(
        "BlockPalette::set (count->0 swap_remove)",
        "Palette",
        50_000,
        t.elapsed(),
        "triggers full 4096-byte rescan".into(),
    );

    let t = Instant::now();
    for _ in 0..10_000u64 {
        let mut h = BlockPalette::Homogeneous(Block::AIR.default_state.id);
        h.set(0, 0, 0, stone);
        black_box(h);
    }
    record(
        "BlockPalette::set (Homogeneous->Hetero)",
        "Palette",
        10_000,
        t.elapsed(),
        "allocates 8KiB temp cube + double scan".into(),
    );

    let t = Instant::now();
    for _ in 0..10_000u64 {
        black_box(pal.convert_network());
    }
    record(
        "BlockPalette::convert_network()",
        "Palette",
        10_000,
        t.elapsed(),
        "packs 4096 entries into Box<[i64]>".into(),
    );

    // 3. Taggable::has_tag linear scan on large tag (hit vs miss worst-case)
    let block = &Block::STONE;
    let t = Instant::now();
    for _ in 0..2_000_000u64 {
        black_box(black_box(block).has_tag(black_box(&tag::Block::MINECRAFT_MINEABLE_PICKAXE)));
    }
    record(
        "Taggable::has_tag (MINEABLE_PICKAXE hit)",
        "Data",
        2_000_000,
        t.elapsed(),
        "early-index hit in slice".into(),
    );

    let miss_block = &Block::AIR;
    let t = Instant::now();
    for _ in 0..2_000_000u64 {
        black_box(
            black_box(miss_block).has_tag(black_box(&tag::Block::MINECRAFT_MINEABLE_PICKAXE)),
        );
    }
    record(
        "Taggable::has_tag (MINEABLE_PICKAXE miss)",
        "Data",
        2_000_000,
        t.elapsed(),
        "full O(N) linear scan of tag slice".into(),
    );

    // 4. AES-128-CFB8 encrypt vs decrypt (1-byte chunks_mut vs full-slice) on 32 KiB buffer
    let key = [0x11u8; 16];
    if let (Ok(mut enc), Ok(mut dec1), Ok(mut dec2)) = (
        cfb8::Encryptor::<aes::Aes128>::new_from_slices(&key, &key),
        cfb8::Decryptor::<aes::Aes128>::new_from_slices(&key, &key),
        cfb8::Decryptor::<aes::Aes128>::new_from_slices(&key, &key),
    ) {
        let mut buf = vec![0xABu8; 32 * 1024];

        let iters = 200u64;
        let t = Instant::now();
        for _ in 0..iters {
            enc.encrypt(&mut buf);
        }
        let enc_dur = t.elapsed();
        let enc_mbs = (iters as f64 * 32.0 / 1024.0) / enc_dur.as_secs_f64();
        record(
            "AES-128-CFB8 encrypt (32 KiB)",
            "Crypto",
            iters,
            enc_dur,
            format!("{enc_mbs:.1} MiB/s (runs on Tokio worker!)"),
        );

        let block_size = cfb8::Decryptor::<aes::Aes128>::block_size();
        let t = Instant::now();
        for _ in 0..iters {
            for b in buf.chunks_mut(block_size) {
                dec1.decrypt(b);
            }
        }
        let dec1_dur = t.elapsed();
        let dec1_mbs = (iters as f64 * 32.0 / 1024.0) / dec1_dur.as_secs_f64();
        record(
            "AES-128-CFB8 decrypt 1B-loop (current)",
            "Crypto",
            iters,
            dec1_dur,
            format!("{dec1_mbs:.1} MiB/s (lib.rs:150)"),
        );

        let t = Instant::now();
        for _ in 0..iters {
            dec2.decrypt(&mut buf);
        }
        let dec2_dur = t.elapsed();
        let dec2_mbs = (iters as f64 * 32.0 / 1024.0) / dec2_dur.as_secs_f64();
        record(
            "AES-128-CFB8 decrypt full-slice",
            "Crypto",
            iters,
            dec2_dur,
            format!(
                "{dec2_mbs:.1} MiB/s ({:.2}x vs 1B-loop)",
                dec1_dur.as_secs_f64() / dec2_dur.as_secs_f64()
            ),
        );

        // Hardware AES-NI / 8-way VAES CFB-8 (`pumpkin_protocol::crypto`)
        let mut hw_enc = pumpkin_protocol::Aes128Cfb8Enc::new(&key, &key);
        let t = Instant::now();
        for _ in 0..iters {
            hw_enc.encrypt(&mut buf);
        }
        let hw_enc_dur = t.elapsed();
        let hw_enc_mbs = (iters as f64 * 32.0 / 1024.0) / hw_enc_dur.as_secs_f64();
        record(
            "HW AES-NI CFB8 encrypt (32 KiB)",
            "Crypto",
            iters,
            hw_enc_dur,
            format!(
                "{hw_enc_mbs:.1} MiB/s ({:.2}x vs cfb8)",
                enc_dur.as_secs_f64() / hw_enc_dur.as_secs_f64()
            ),
        );

        let mut hw_dec = pumpkin_protocol::Aes128Cfb8Dec::new(&key, &key);
        let dec_iters = 2000u64;
        let t = Instant::now();
        for _ in 0..dec_iters {
            hw_dec.decrypt(&mut buf);
        }
        let hw_dec_dur = t.elapsed();
        let hw_dec_mbs = (dec_iters as f64 * 32.0 / 1024.0) / hw_dec_dur.as_secs_f64();
        record(
            "HW VAES-8x CFB8 decrypt (32 KiB)",
            "Crypto",
            dec_iters,
            hw_dec_dur,
            format!(
                "{hw_dec_mbs:.1} MiB/s ({:.2}x vs cfb8)",
                (dec1_dur.as_secs_f64() / iters as f64)
                    / (hw_dec_dur.as_secs_f64() / dec_iters as f64)
            ),
        );
    }

    // 5. Zlib-rs compression (level 4 vs level 1) vs Zstd (zrip) on a real 32 KiB chunk payload
    let world_gen = get_world_gen(
        Seed(42),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
    );
    let sample_chunk =
        match generate_single_chunk(&world_gen, &StubPortal, 0, 0, StagedChunkEnum::Full) {
            Chunk::Level(c) => c,
            Chunk::Proto(_) => ChunkData::empty_sync(0, 0),
        };
    let mut chunk_net_payload = Vec::with_capacity(48 * 1024);
    let _ =
        CChunkData(&sample_chunk).write_packet_data(&mut chunk_net_payload, &CURRENT_MC_VERSION);

    let mut scratch = Vec::with_capacity(chunk_net_payload.len() + 1024);
    let mut comp_l4 = Compress::new(Compression::new(4), true);
    let t = Instant::now();
    let mut out_l4 = 0usize;
    for _ in 0..500u64 {
        scratch.clear();
        comp_l4.reset();
        let _ = comp_l4.compress_vec(&chunk_net_payload, &mut scratch, FlushCompress::Finish);
        out_l4 = scratch.len();
    }
    let d_l4 = t.elapsed();
    record(
        "zlib-rs compress L4 (real CChunkData)",
        "Compression",
        500,
        d_l4,
        format!(
            "{}B -> {}B ({:.1} MiB/s)",
            chunk_net_payload.len(),
            out_l4,
            (500.0 * chunk_net_payload.len() as f64 / (1024.0 * 1024.0)) / d_l4.as_secs_f64()
        ),
    );

    let mut comp_l1 = Compress::new(Compression::new(1), true);
    let t = Instant::now();
    let mut out_l1 = 0usize;
    for _ in 0..500u64 {
        scratch.clear();
        comp_l1.reset();
        let _ = comp_l1.compress_vec(&chunk_net_payload, &mut scratch, FlushCompress::Finish);
        out_l1 = scratch.len();
    }
    let d_l1 = t.elapsed();
    record(
        "zlib-rs compress L1 (real CChunkData)",
        "Compression",
        500,
        d_l1,
        format!(
            "{}B -> {}B ({:.1} MiB/s)",
            chunk_net_payload.len(),
            out_l1,
            (500.0 * chunk_net_payload.len() as f64 / (1024.0 * 1024.0)) / d_l1.as_secs_f64()
        ),
    );

    let backend = pumpkin_protocol::deflate::backend_name();
    let mut ld_l4 = pumpkin_protocol::deflate::ZlibCompressor::new(4);
    let mut ld_compressed = Vec::with_capacity(chunk_net_payload.len());
    let _ = ld_l4.compress_into(&chunk_net_payload, &mut ld_compressed);

    let mut flate_dec = flate2::Decompress::new(true);
    let mut flate_out = vec![0u8; chunk_net_payload.len() + 1];
    let t = Instant::now();
    for _ in 0..2000u64 {
        flate_dec.reset(true);
        let _ = flate_dec.decompress(
            &ld_compressed,
            &mut flate_out,
            flate2::FlushDecompress::None,
        );
    }
    let d_flate_dec = t.elapsed();
    record(
        "zlib-rs decompress (real CChunkData)",
        "Compression",
        2000,
        d_flate_dec,
        format!(
            "{}B -> {}B ({:.1} MiB/s)",
            ld_compressed.len(),
            chunk_net_payload.len(),
            (2000.0 * chunk_net_payload.len() as f64 / (1024.0 * 1024.0))
                / d_flate_dec.as_secs_f64()
        ),
    );

    let mut ld_dec = pumpkin_protocol::deflate::ZlibDecompressor::new();
    let mut ld_out = Vec::with_capacity(chunk_net_payload.len());
    let t = Instant::now();
    for _ in 0..2000u64 {
        let _ = ld_dec.decompress_exact(&ld_compressed, &mut ld_out, chunk_net_payload.len());
    }
    let d_ld_dec = t.elapsed();
    record(
        &format!("{backend} decompress (real CChunkData)"),
        "Compression",
        2000,
        d_ld_dec,
        format!(
            "{}B -> {}B ({:.1} MiB/s, {:.2}x vs zlib-rs)",
            ld_compressed.len(),
            ld_out.len(),
            (2000.0 * chunk_net_payload.len() as f64 / (1024.0 * 1024.0)) / d_ld_dec.as_secs_f64(),
            d_flate_dec.as_secs_f64() / d_ld_dec.as_secs_f64()
        ),
    );

    if let Ok(mut zstd_ctx) = zrip::CompressContext::new(1) {
        let t = Instant::now();
        let mut out_zstd = 0usize;
        for _ in 0..500u64 {
            if let Ok(out) = zstd_ctx.compress(&chunk_net_payload) {
                out_zstd = out.len();
                black_box(out);
            }
        }
        let d_zstd = t.elapsed();
        record(
            "zrip zstd L1 (real CChunkData)",
            "Compression",
            500,
            d_zstd,
            format!(
                "{}B -> {}B ({:.1} MiB/s)",
                chunk_net_payload.len(),
                out_zstd,
                (500.0 * chunk_net_payload.len() as f64 / (1024.0 * 1024.0)) / d_zstd.as_secs_f64()
            ),
        );
    }

    // 6. NBT write/read & size_of::<NbtTag>
    let mut compound = NbtCompound::new();
    for i in 0..32 {
        compound.put_int(&format!("field_{i}"), i);
    }
    compound.put(
        "BlockStates",
        NbtTag::LongArray(vec![0x1234_5678_9ABC_DEF0; 256]),
    );
    let nbt_bytes = Nbt::new(String::new(), compound.clone()).write();
    let t = Instant::now();
    for _ in 0..20_000u64 {
        black_box(Nbt::new(String::new(), compound.clone()).write());
    }
    record(
        "Nbt::write (clone + serialize)",
        "NBT",
        20_000,
        t.elapsed(),
        format!(
            "size_of::<NbtTag>()={}B, payload={}B",
            std::mem::size_of::<NbtTag>(),
            nbt_bytes.len()
        ),
    );

    let t = Instant::now();
    for _ in 0..20_000u64 {
        let mut cursor = std::io::Cursor::new(&nbt_bytes[..]);
        let mut reader = deserializer::NbtReadHelperJava::new(&mut cursor);
        let _ = black_box(Nbt::read(&mut reader));
    }
    record(
        "Nbt::read (Java DOM)",
        "NBT",
        20_000,
        t.elapsed(),
        "allocates SipHash HashMap<Box<str>, NbtTag>".into(),
    );

    results
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads((cpus / 4).clamp(2, 4))
        .max_blocking_threads(16)
        .thread_name("Tokio-IO")
        .enable_all()
        .build()?;
    rt.block_on(async_main(cpus))
}

async fn async_main(cpus: usize) -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads((cpus / 8).clamp(2, 4))
        .thread_name(|i| format!("Rayon-Worker-{i}"))
        .build_global();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out_dir = PathBuf::from("profiles/suite");
    let mut only: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" if i + 1 < args.len() => {
                out_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--only" if i + 1 < args.len() => {
                only = Some(args[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }
    std::fs::create_dir_all(&out_dir)?;

    let should_run = |key: &str| only.as_deref().is_none_or(|f| f == "all" || f == key);

    let mut scenarios = Vec::new();
    let mut micro_benchmarks = Vec::new();

    if should_run("worldgen") {
        let (a, b) = run_worldgen(&out_dir).await?;
        scenarios.push(a);
        scenarios.push(b);
    }
    if should_run("chunk_io") {
        scenarios.push(run_chunk_io(&out_dir).await?);
    }
    if should_run("entities_audited") {
        scenarios.push(run_entities_audited(&out_dir).await?);
    }
    if should_run("entities_mixed_ai") {
        scenarios.push(run_entities_mixed_ai(&out_dir).await?);
    }
    if should_run("entities_crowd") {
        scenarios.push(run_entities_crowd(&out_dir).await?);
    }
    if should_run("multiplayer_net") {
        scenarios.push(run_multiplayer_net(&out_dir).await?);
    }
    if should_run("world_mutations") {
        let (a, b) = run_world_mutations(&out_dir).await?;
        scenarios.push(a);
        scenarios.push(b);
    }
    if should_run("micro") {
        micro_benchmarks = run_micro_benchmarks();
    }

    let summary = MasterSummary {
        logical_cpus: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        scenarios,
        micro_benchmarks,
    };
    let summary_path = out_dir.join("master_summary.json");
    std::fs::write(&summary_path, serde_json::to_string_pretty(&summary)?)?;
    println!(
        "\n=========================================================================================="
    );
    println!("  MASTER SUMMARY SAVED TO: {}", summary_path.display());
    println!(
        "=========================================================================================="
    );
    Ok(())
}
