use serde::{Deserialize, Serialize};

/// High-level subsystem category used to group spans in summaries and flamegraphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Category {
    Server,
    World,
    ChunkGen,
    ChunkIo,
    Lighting,
    Entity,
    MobAi,
    Physics,
    Block,
    BlockEntity,
    Network,
    Protocol,
    Nbt,
    Plugin,
    Other,
}

impl Category {
    pub const ALL: &'static [Self] = &[
        Self::Server,
        Self::World,
        Self::ChunkGen,
        Self::ChunkIo,
        Self::Lighting,
        Self::Entity,
        Self::MobAi,
        Self::Physics,
        Self::Block,
        Self::BlockEntity,
        Self::Network,
        Self::Protocol,
        Self::Nbt,
        Self::Plugin,
        Self::Other,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Server => "Server",
            Self::World => "World",
            Self::ChunkGen => "ChunkGen",
            Self::ChunkIo => "ChunkIO",
            Self::Lighting => "Lighting",
            Self::Entity => "Entity",
            Self::MobAi => "MobAI",
            Self::Physics => "Physics",
            Self::Block => "Block",
            Self::BlockEntity => "BlockEntity",
            Self::Network => "Network",
            Self::Protocol => "Protocol",
            Self::Nbt => "NBT",
            Self::Plugin => "Plugin",
            Self::Other => "Other",
        }
    }

    #[must_use]
    pub const fn color_hex(self) -> &'static str {
        match self {
            Self::Server => "#64748b",
            Self::World => "#3b82f6",
            Self::ChunkGen => "#10b981",
            Self::ChunkIo => "#14b8a6",
            Self::Lighting => "#eab308",
            Self::Entity => "#f97316",
            Self::MobAi => "#ef4444",
            Self::Physics => "#ec4899",
            Self::Block => "#8b5cf6",
            Self::BlockEntity => "#a855f7",
            Self::Network => "#06b6d4",
            Self::Protocol => "#0ea5e9",
            Self::Nbt => "#84cc16",
            Self::Plugin => "#d946ef",
            Self::Other => "#94a3b8",
        }
    }
}

macro_rules! define_spans {
    ($( $variant:ident => ($name:expr, $cat:ident) ),* $(,)?) => {
        /// Compile-time span identifier for zero-allocation O(1) profiling.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[repr(u16)]
        pub enum SpanId {
            $( $variant, )*
        }

        impl SpanId {
            pub const ALL: &'static [Self] = &[
                $( Self::$variant, )*
            ];

            pub const COUNT: usize = Self::ALL.len();

            #[must_use]
            pub const fn index(self) -> usize {
                self as usize
            }

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )*
                }
            }

            #[must_use]
            pub const fn category(self) -> Category {
                match self {
                    $( Self::$variant => Category::$cat, )*
                }
            }
        }
    };
}

define_spans! {
    // Server tick loop
    ServerTick => ("server.tick", Server),
    ServerSuspendFlushes => ("server.suspend_flushes", Network),
    ServerTickWorlds => ("server.tick_worlds", Server),
    ServerDatapackTick => ("server.datapack_tick", Server),
    ServerPluginTickLoaders => ("server.plugin_tick_loaders", Plugin),
    ServerScheduledFunctions => ("server.scheduled_functions", Server),
    ServerSyncGameTime => ("server.sync_game_time", Server),
    ServerPlayerDataTick => ("server.player_data_tick", Server),
    ServerFlushBlockUpdates => ("server.flush_block_updates", Block),
    ServerResumeFlushes => ("server.resume_flushes", Network),
    ServerUpdateTickTimes => ("server.update_tick_times", Server),

    // World tick phases
    WorldTick => ("world.tick", World),
    WorldPreTickFlush => ("world.pre_tick_flush", Block),
    WorldFlushBlockUpdates => ("world.flush_block_updates", Block),
    WorldFlushSyncedBlockEvents => ("world.flush_synced_block_events", Block),
    WorldProcessPoiChunks => ("world.process_poi_chunks", World),
    WorldInboundPackets => ("world.inbound_packets", Network),
    WorldUpdateActiveChunks => ("world.update_active_chunks", World),
    WorldSpawnStateNew => ("world.spawn_state_new", World),
    WorldTickEnvironment => ("world.tick_environment", World),
    WorldRaidsTick => ("world.raids_tick", World),
    WorldTickChunks => ("world.tick_chunks", World),
    WorldPlayersTick => ("world.players_tick", Entity),
    WorldPlayersPushAndTouch => ("world.players_push_touch", Physics),
    WorldEntitiesFilter => ("world.entities_filter", Entity),
    WorldEntitiesIslandsPlan => ("world.entities_islands_plan", Entity),
    WorldIslandsReachCollect => ("world.islands.reach_collect", Entity),
    WorldIslandsResolve => ("world.islands.resolve", Entity),
    WorldIslandsPruneBlockWrites => ("world.islands.prune_block_writes", Entity),
    WorldIslandsPartition => ("world.islands.partition", Entity),
    WorldEntitiesTick => ("world.entities_tick", Entity),
    WorldEntitiesOrderSpawns => ("world.entities_order_spawns", Entity),
    WorldEntityTracker => ("world.entity_tracker", Network),
    WorldBlockEntitiesCollect => ("world.block_entities_collect", BlockEntity),
    WorldBlockEntitiesTick => ("world.block_entities_tick", BlockEntity),
    WorldBlockEntityType => ("world.block_entity.type", BlockEntity),
    WorldFlushComparators => ("world.flush_comparators", BlockEntity),
    WorldChunkLoadingNotify => ("world.chunk_loading_notify", ChunkIo),
    WorldDragonFightTick => ("world.dragon_fight_tick", World),

    // Chunk ticking sub-phases
    ChunkTickGetData => ("chunk_tick.get_tick_data", World),
    ChunkTickBlockScheduled => ("chunk_tick.block_scheduled", Block),
    ChunkTickFluidScheduled => ("chunk_tick.fluid_scheduled", Block),
    ChunkTickRandom => ("chunk_tick.random_ticks", Block),
    ChunkTickWeather => ("chunk_tick.weather", World),
    ChunkTickSpawning => ("chunk_tick.natural_spawning", World),
    ChunkTickSpecialSpawners => ("chunk_tick.special_spawners", World),
    ChunkTickInhabitedTime => ("chunk_tick.inhabited_time", World),

    // Blocks, Redstone, Fluids, Neighbor updates
    BlockSetState => ("block.set_state", Block),
    BlockSendUpdated => ("block.send_updated_nav_notify", Block),
    BlockNeighborUpdate => ("block.neighbor_update", Block),
    BlockRedstoneWireUpdate => ("block.redstone_wire_update", Block),
    BlockFluidTick => ("block.fluid_tick", Block),
    BlockFluidPathfinder => ("block.fluid_pathfinder", Block),
    BlockPaletteSet => ("block.palette_set", Block),
    BlockPaletteSwapRemoveScan => ("block.palette_swap_remove_scan", Block),
    BlockPaletteConvertNetwork => ("block.palette_convert_network", Protocol),
    BlockPaletteFromFn => ("block.palette_from_fn", ChunkGen),

    // Entity, Physics & Mob AI
    EntityTickType => ("entity.tick.type", Entity),
    EntityBaseTick => ("entity.base_tick", Entity),
    EntityUpdateFluid => ("entity.update_fluid_interaction", Physics),
    EntityMove => ("entity.move_entity", Physics),
    EntityAdjustCollisions => ("entity.adjust_collisions", Physics),
    EntityGetEntityCollisions => ("entity.get_entity_collisions", Physics),
    EntityGetBlockCollisions => ("entity.get_block_collisions", Physics),
    EntitySetPos => ("entity.set_pos", Physics),
    EntityTickBlockCollisions => ("entity.tick_block_collisions", Physics),
    EntityIndexRebuild => ("entity.index_rebuild", Physics),
    EntityIndexQuery => ("entity.index_query", Physics),
    LivingTick => ("living.tick", Entity),
    LivingTickMovement => ("living.tick_movement", Physics),
    LivingTravel => ("living.travel", Physics),
    LivingPushEntities => ("living.push_entities", Physics),
    LivingRefreshAttributes => ("living.refresh_dirty_attributes", Entity),
    MobCheckDespawn => ("mob.check_despawn", MobAi),
    MobServerAiStep => ("mob.server_ai_step", MobAi),
    MobGoalSelectorTick => ("mob.goal_selector_tick", MobAi),
    MobNavigatorTick => ("mob.navigator_tick", MobAi),
    MobPathfinderFindPath => ("mob.pathfinder_find_path", MobAi),
    MobPathGetPathType => ("mob.path_get_path_type", MobAi),
    MobBrainTick => ("mob.brain_tick", MobAi),
    MobControlsTick => ("mob.controls_tick", MobAi),
    PoiSectionsToVillage => ("poi.sections_to_village", World),

    // Player & Chunk Streaming
    PlayerTick => ("player.tick", Entity),
    PlayerInboundPackets => ("player.process_inbound_packets", Network),
    PlayerInboundPacketType => ("player.inbound_packet.type", Network),
    PlayerChunkSend => ("player.chunk_send", Network),
    PlayerChunkEncodeBatch => ("player.chunk_encode_batch", Protocol),
    PlayerChunkWriteData => ("player.chunk_write_data", Protocol),
    PlayerChunkPairEntities => ("player.chunk_pair_entities", Network),
    PlayerChunkerUpdate => ("player.chunker_update", World),

    // Entity Tracker
    TrackerCollect => ("tracker.collect_entities", Network),
    TrackerMovedPass => ("tracker.moved_entities_pass", Network),
    TrackerUnmovedPass => ("tracker.unmoved_entities_pass", Network),
    TrackerSendChanges => ("tracker.send_changes", Network),
    TrackerBedrockMove => ("tracker.send_bedrock_move", Network),
    TrackerUpdatePlayerChunks => ("tracker.update_player_chunks", Network),

    // Networking & Protocol
    NetInboundReadPacket => ("net.inbound.read_packet", Protocol),
    NetInboundDecrypt => ("net.inbound.decrypt", Protocol),
    NetInboundDecompress => ("net.inbound.decompress", Protocol),
    NetOutboundSerialize => ("net.outbound.serialize_packet", Protocol),
    NetOutboundTranslate => ("net.outbound.translate_outgoing", Network),
    NetOutboundWriterBatch => ("net.outbound.writer_batch", Network),
    NetOutboundFrameBatch => ("net.outbound.frame_batch", Protocol),
    NetOutboundCompress => ("net.outbound.compress", Protocol),
    NetOutboundEncryptWrite => ("net.outbound.encrypt_and_write", Protocol),
    NetOutboundFlush => ("net.outbound.flush", Network),

    // World Generation Pipeline
    ChunkGenStageEmpty => ("chunkgen.stage.empty", ChunkGen),
    ChunkGenStageBiomes => ("chunkgen.stage.biomes", ChunkGen),
    ChunkGenStageStructureStart => ("chunkgen.stage.structure_start", ChunkGen),
    ChunkGenStageStructureRefs => ("chunkgen.stage.structure_refs", ChunkGen),
    ChunkGenStageNoise => ("chunkgen.stage.noise", ChunkGen),
    ChunkGenStageSurface => ("chunkgen.stage.surface", ChunkGen),
    ChunkGenStageCarvers => ("chunkgen.stage.carvers", ChunkGen),
    ChunkGenStageFeatures => ("chunkgen.stage.features", ChunkGen),
    ChunkGenStageLighting => ("chunkgen.stage.lighting", Lighting),
    ChunkGenStageSpawn => ("chunkgen.stage.spawn", ChunkGen),
    ChunkGenStageFull => ("chunkgen.stage.full_upgrade", ChunkGen),
    ChunkGenNoiseRouter => ("chunkgen.noise.router_density", ChunkGen),
    ChunkGenNoiseAquifer => ("chunkgen.noise.populate_aquifer", ChunkGen),
    ChunkGenNoiseInterpolated => ("chunkgen.noise.interpolated_sampler", ChunkGen),
    ChunkGenNoiseRangeChoice => ("chunkgen.noise.range_choice", ChunkGen),
    ChunkGenSurfaceBuild => ("chunkgen.surface.build", ChunkGen),
    ChunkGenSurfaceBiomeSnapshot => ("chunkgen.schedule.surface_biome_snapshot", ChunkGen),
    ChunkGenScheduleResort => ("chunkgen.schedule.resort_work", ChunkGen),
    ChunkGenScheduleGc => ("chunkgen.schedule.gc_deps", ChunkGen),
    ChunkGenScheduleDispatch => ("chunkgen.schedule.dispatch", ChunkGen),

    // Lighting
    LightWorldgenSky => ("light.worldgen_sky", Lighting),
    LightWorldgenBlock => ("light.worldgen_block", Lighting),
    LightRuntimeUpdate => ("light.runtime_update", Lighting),
    LightRuntimeBlockBfs => ("light.runtime_block_bfs", Lighting),
    LightRuntimeSkyBfs => ("light.runtime_sky_bfs", Lighting),
    LightRuntimeSkyScan => ("light.runtime_has_open_sky", Lighting),

    // Chunk IO & Persistence & NBT
    ChunkIoReadWork => ("chunk_io.read_work", ChunkIo),
    ChunkIoWriteWork => ("chunk_io.write_work", ChunkIo),
    ChunkIoFetchChunks => ("chunk_io.fetch_chunks", ChunkIo),
    ChunkIoSavePending => ("chunk_io.save_pending", ChunkIo),
    ChunkIoSerializeAnvil => ("chunk_io.serialize_anvil", ChunkIo),
    ChunkIoDeserializeAnvil => ("chunk_io.deserialize_anvil", ChunkIo),
    ChunkIoSerializePump => ("chunk_io.serialize_pump", ChunkIo),
    ChunkIoDeserializePump => ("chunk_io.deserialize_pump", ChunkIo),
    NbtWrite => ("nbt.write", Nbt),
    NbtRead => ("nbt.read", Nbt),

    // Plugins
    PluginEventCheck => ("plugin.has_handlers", Plugin),
    PluginEventFire => ("plugin.fire_blocking", Plugin),

    // Custom / Benchmark harness
    BenchmarkScenario => ("bench.scenario", Other),
    Custom => ("custom", Other),
}

macro_rules! define_counters {
    ($( $variant:ident => ($name:expr, $unit:expr, $desc:expr) ),* $(,)?) => {
        /// Compile-time subsystem diagnostic counter identifier.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[repr(u16)]
        pub enum CounterId {
            $( $variant, )*
        }

        impl CounterId {
            pub const ALL: &'static [Self] = &[
                $( Self::$variant, )*
            ];

            pub const COUNT: usize = Self::ALL.len();

            #[must_use]
            pub const fn index(self) -> usize {
                self as usize
            }

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )*
                }
            }

            #[must_use]
            pub const fn unit(self) -> &'static str {
                match self {
                    $( Self::$variant => $unit, )*
                }
            }

            #[must_use]
            pub const fn description(self) -> &'static str {
                match self {
                    $( Self::$variant => $desc, )*
                }
            }
        }
    };
}

define_counters! {
    // World & Block lookups
    BlockStateGets => ("world.block_state_gets", "calls", "Level::get_block_state lookups (DashMap + RwLock)"),
    BlockStateSets => ("world.block_state_sets", "calls", "World::set_block_state mutations"),
    BlockNeighborUpdates => ("world.block_neighbor_updates", "updates", "Neighbor updates executed"),
    BlockNavInvalidations => ("world.block_nav_invalidations", "visits", "Entity visits inside send_block_updated"),
    BlockUpdatesFlushed => ("world.block_updates_flushed", "blocks", "Dirty block positions flushed to clients"),
    BedrockWastedBlockPackets => ("world.bedrock_wasted_packets", "packets", "Bedrock update packets constructed when 0 Bedrock clients present"),

    // Palette
    PaletteHomoToHetero => ("palette.homo_to_hetero", "events", "Homogeneous-to-heterogeneous 8KiB cube transitions"),
    PaletteSwapRemoveRescan => ("palette.swap_remove_rescan", "events", "Full 4096-element subchunk rescans on palette swap_remove"),
    PaletteConvertNetwork => ("palette.convert_network", "sections", "Sections converted via convert_network()"),

    // Chunk ticks
    ScheduledBlockTicks => ("chunk_tick.scheduled_block_ticks", "ticks", "Scheduled block ticks executed"),
    ScheduledFluidTicks => ("chunk_tick.scheduled_fluid_ticks", "ticks", "Scheduled fluid ticks executed"),
    RandomTicksExecuted => ("chunk_tick.random_ticks", "ticks", "Random block/fluid ticks executed"),

    // Entities & Islands
    EntitiesTicked => ("entities.ticked", "entities", "Individual entity ticks executed"),
    IslandsPlannedTicks => ("islands.planned_ticks", "ticks", "Ticks that ran entity island planning"),
    IslandsParallelTicks => ("islands.parallel_ticks", "ticks", "Ticks that executed entities in parallel islands"),
    IslandsSerialFallbackTicks => ("islands.serial_fallback_ticks", "ticks", "Ticks that fell back to serial entity execution"),
    IslandsAuditedEntities => ("islands.audited_entities", "entities", "Entity reach reports using audited narrow bounds"),
    IslandsConservativeEntities => ("islands.conservative_entities", "entities", "Entity reach reports using huge conservative bounds"),
    IslandsTotalCreated => ("islands.total_created", "islands", "Total islands produced across planned ticks"),
    EntityIndexRebuilds => ("entity_index.rebuilds", "rebuilds", "Full O(N) EntityIndex rebuilds after ArcSwap change"),
    EntityIndexCellCrossings => ("entity_index.cell_crossings", "moves", "Entity 4-block cell crossings acquiring write lock"),
    GoalSelectorCalls => ("mob_ai.goal_selector_calls", "locks", "GoalSelector per-goal Mutex+Condvar round-trips"),
    PathfinderSearches => ("mob_ai.pathfinder_searches", "searches", "A* PathFinder::find_path executions"),
    PathGetTypeCalls => ("mob_ai.path_get_type_calls", "calls", "PathNavigation::get_path_type calls (72KiB alloc site)"),

    // Chunk Gen & Lighting & IO
    ChunksGenerated => ("chunkgen.chunks_completed", "chunks", "Chunks upgraded to Full stage"),
    EncodedChunkCacheHits => ("chunk_net.cache_hits", "hits", "World::encoded_chunk_cache hits"),
    EncodedChunkCacheMisses => ("chunk_net.cache_misses", "misses", "World::encoded_chunk_cache misses"),
    LightSkyFullAllocFromFill => ("light.fill_allocated_full", "sections", "LightContainer::fill() allocating 2KiB Full array instead of Empty"),
    LightRuntimeUpdates => ("light.runtime_updates", "updates", "Synchronous DynamicLightEngine::update_lighting_at calls"),
    LightRuntimeSkyScans => ("light.runtime_sky_scans", "scans", "has_open_sky_above vertical column scans"),

    // Networking & Protocol
    NetInboundPackets => ("net.inbound_packets", "packets", "Inbound Java packets decoded"),
    NetInboundBytes => ("net.inbound_bytes", "bytes", "Inbound Java payload bytes decoded"),
    NetOutboundPackets => ("net.outbound_packets", "packets", "Outbound Java packets enqueued"),
    NetOutboundBytesRaw => ("net.outbound_bytes_raw", "bytes", "Outbound uncompressed packet bytes"),
    NetOutboundBytesCompressed => ("net.outbound_bytes_compressed", "bytes", "Outbound compressed payload bytes"),
    NetOutboundCompressCalls => ("net.outbound_compress_calls", "calls", "Per-player zlib compression calls"),
    NetOutboundSpawnBlocking => ("net.outbound_spawn_blocking", "offloads", "Tokio spawn_blocking offloads for outbound framing"),
    NetOutboundEncryptBytes => ("net.outbound_encrypt_bytes", "bytes", "Bytes encrypted via AES-CFB8 on Tokio worker"),
    NetOutboundWriterWakeups => ("net.outbound_writer_wakeups", "wakeups", "Outbound writer task wakeups"),
    NetOutboundFlushes => ("net.outbound_flushes", "flushes", "Socket flush() calls"),
    NetTranslateOutgoingCalls => ("net.translate_outgoing_calls", "calls", "Per-packet translate_outgoing calls (Arc + SipHash check)"),

    // Plugins
    PluginEventChecks => ("plugin.event_checks", "checks", "PluginManager::has_handlers lookups"),
    PluginEventsFired => ("plugin.events_fired", "events", "Plugin events dispatched with >=1 handler"),
}
