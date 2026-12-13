//! Modular Guildmark Fusion RPG Server Runtime (Slices D2, D3, D4, D5, D6) hosted inside `PunyPumpkin`.
//!
//! Covers all 7 RPG custom payload channels (`guildmark:quest`, `guildmark:world_map`,
//! `guildmark:dialogue`, `guildmark:settlement`, `guildmark:story`, `guildmark:sea`,
//! `guildmark:empire`), initial player login sync, 20 Hz living-world / boss / multi-crew ship
//! simulation, idempotent village/capital/wonder world materialization, and live
//! `punypumpkin:continental_lod` v3 horizon broadcasts.

use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use guildmark_protocol::d2_contracts::{
    PinKind, QuestC2S, QuestS2C, SFX_MARKS_RECOVER, SFX_UI_CLOSE, SFX_UI_PAGE, SFX_UI_SEAL,
    WorldMapC2S, WorldMapS2C,
};
use guildmark_protocol::d3_world::{
    DialogueC2S, SettlementC2S, SettlementS2C,
};
use guildmark_protocol::d4_story::{
    BossKind, CapitalDistrictKind, CourtierKind, SFX_BOSS_APPEAR, SFX_FOE_VANQUISHED, StoryC2S,
    StoryS2C,
};
use guildmark_protocol::d5_sea::{CookStation, CrewSeat, SeaC2S, SeaS2C, ShipClass};
use guildmark_protocol::d6_empire::{
    CharterPath, EmpireC2S, EmpireS2C, FealtyTier, WonderKind, WonderStage,
};
use guildmark_protocol::{
    AudioAtmoS2C, CHANNEL_AUDIO_ATMO, CHANNEL_DIALOGUE, CHANNEL_EMPIRE, CHANNEL_QUEST,
    CHANNEL_SEA, CHANNEL_SETTLEMENT, CHANNEL_STORY, CHANNEL_WORLD_MAP,
};
use guildmark_server::d2_contracts::PlayerLocation;
use guildmark_server::d3_world::{
    BuildingKind, CoachRideRequest, VillageMaterializationDescriptor,
};
use guildmark_server::d4_story::{CompanionDeed, GeneratedCapitalLayout};
use guildmark_server::d5_sea::WaterSample;
use guildmark_server::d6_empire::{EmpireOutcome, WonderBlockMutationBatch};
use guildmark_world::{CapitalSite, ContinentalLodHandshake, RegionKind, block_to_macro};
use pumpkin_data::Block;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::EntityType;
use pumpkin_protocol::java::client::play::CCustomPayload;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use pumpkin_world::world::BlockFlags;
use rustc_hash::FxHashSet;
use tracing::{info, warn};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::mob::spawn::{EntitySpawnReason, finalize_spawn};
use crate::entity::player::Player;
use crate::entity::r#type::from_type;
use crate::net::ClientPlatform;
use crate::world::World;

/// Default horizontal fog-of-war reveal radius in blocks around exploring players.
const MAP_REVEAL_RADIUS_BLOCKS: i32 = 96;
/// Number of deterministic living-world villages seeded for a fresh Chronicle.
const DEFAULT_LIVING_WORLD_VILLAGES: usize = 300;
/// Maximum persisted ship IDs probed on server startup to restore join-sync roster.
const STARTUP_SHIP_PROBE_LIMIT: u64 = 128;

/// Lightweight transient bridge state owned by [`World`] for Guildmark Slices D2–D6.
///
/// Designed for zero steady-state allocations on the 20 Hz tick thread.
pub struct GuildmarkRpgRuntime {
    /// Village IDs whose plaza/buildings/townsfolk have been materialized in-world (idempotent).
    materialized_villages: Mutex<FxHashSet<i64>>,
    /// Capital IDs whose gatehouses/bastions/plaza have been materialized in-world (idempotent).
    materialized_capitals: Mutex<FxHashSet<i64>>,
    /// Active Field Boss / Lair Boss live `entity_id -> encounter_id` lookup.
    boss_entity_to_encounter: DashMap<i32, i64>,
    /// Spawned Townsfolk Villager `world_entity_id -> (village_id, living_world_npc_entity_id)`.
    spawned_townsfolk_map: DashMap<i32, (i64, i32)>,
    /// Active ship IDs tracked for fast join-sync fan-out.
    known_ship_ids: Mutex<Vec<u64>>,
    /// Last 32-block fog cell revealed per player UUID to avoid redundant `reveal_position` calls.
    pub(crate) last_fog_cell: DashMap<Uuid, (i32, i32)>,
    /// Last game day already processed by `empire_tick_day`.
    last_empire_day: AtomicI64,
    /// Monotonic tick counter for staggered 1 Hz / 0.5 Hz RPG housekeeping.
    tick_counter: AtomicU64,
    /// Last broadcast `continental_lod` v3 World Era (`1..=5`).
    last_lod_era: AtomicU8,
    /// Last broadcast `continental_lod` v3 completed World-Wonder bitmask.
    last_lod_wonders_mask: AtomicU64,
}

impl Default for GuildmarkRpgRuntime {
    fn default() -> Self {
        Self {
            materialized_villages: Mutex::new(FxHashSet::default()),
            materialized_capitals: Mutex::new(FxHashSet::default()),
            boss_entity_to_encounter: DashMap::new(),
            spawned_townsfolk_map: DashMap::new(),
            known_ship_ids: Mutex::new(Vec::new()),
            last_fog_cell: DashMap::new(),
            last_empire_day: AtomicI64::new(0),
            tick_counter: AtomicU64::new(0),
            last_lod_era: AtomicU8::new(1),
            last_lod_wonders_mask: AtomicU64::new(0),
        }
    }
}

impl GuildmarkRpgRuntime {
    /// Initializes startup bookkeeping (probing persisted ships and initial LOD era/mask) in `<1ms`.
    pub fn init_from_server(&self, gm_srv: &guildmark_server::GuildmarkServer, seed: i64) {
        self.last_lod_era
            .store(gm_srv.world_era(), Ordering::Relaxed);
        self.last_lod_wonders_mask
            .store(gm_srv.built_wonders_mask(), Ordering::Relaxed);

        // Seed the 300-village off-screen living world deterministically if Chronicle is fresh (<2ms).
        let seeded_count = gm_srv.with_living_world_mut(|lw| {
            if lw.village_count() == 0 {
                lw.seed_deterministic_world(seed, DEFAULT_LIVING_WORLD_VILLAGES);
                lw.village_count()
            } else {
                0
            }
        });
        if seeded_count > 0 {
            info!(
                "Guildmark Living World seeded {seeded_count} deterministic villages (seed={seed})"
            );
        }

        // Recover persisted ships into the join-sync roster without touching SQLite again.
        let mut recovered_ships = Vec::new();
        gm_srv.with_sea(|sea| {
            for ship_id in 1..=STARTUP_SHIP_PROBE_LIMIT {
                if sea.ship_kinematics(ship_id).is_some() {
                    recovered_ships.push(ship_id);
                }
            }
        });
        if !recovered_ships.is_empty() {
            let mut guard = self
                .known_ship_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = recovered_ships;
        }
    }

    fn track_ship(&self, ship_id: u64) {
        let mut guard = self
            .known_ship_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains(&ship_id) {
            guard.push(ship_id);
        }
    }

    fn untrack_ship(&self, ship_id: u64) {
        let mut guard = self
            .known_ship_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|&id| id != ship_id);
    }

    fn ship_ids_snapshot(&self) -> Vec<u64> {
        self.known_ship_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn send_raw_payload(player: &Player, channel: &str, bytes: &[u8]) {
    player.try_send_client_packet(&CCustomPayload::new(channel, bytes));
    if let ClientPlatform::Java(ref java_client) = *player.client {
        java_client.flush_channel();
    }
}

const fn boss_host_entity_type(kind: BossKind) -> &'static EntityType {
    match kind {
        BossKind::FallenWarden | BossKind::HollowKing => &EntityType::WITHER_SKELETON,
        BossKind::HollowSoldier => &EntityType::ZOMBIE,
        BossKind::HillTroll => &EntityType::RAVAGER,
        BossKind::DuskRider => &EntityType::STRAY,
        BossKind::Renegade => &EntityType::EVOKER,
        BossKind::ElderDragon => &EntityType::WARDEN,
        BossKind::OutlawCaptain => &EntityType::VINDICATOR,
    }
}

fn extract_empire_sfx(msg: &EmpireS2C) -> Option<&str> {
    match msg {
        EmpireS2C::ActionFeedback { sfx_cue, .. }
        | EmpireS2C::WarFrontUpdated { sfx_cue, .. }
        | EmpireS2C::WonderProgressUpdated { sfx_cue, .. }
        | EmpireS2C::DynastyAndCouncilUpdated { sfx_cue, .. }
        | EmpireS2C::VassalLedgerUpdated { sfx_cue, .. } => sfx_cue.as_deref(),
        EmpireS2C::OverviewSnapshot { .. } | EmpireS2C::EraAndWondersUpdated { .. } => None,
    }
}

impl World {
    // ── Packet Delivery Helpers ──────────────────────────────────────────────────────────────────

    /// Sends raw custom payload bytes to a single Java player on `channel` and flushes.
    pub fn send_guildmark_channel(&self, player: &Player, channel: &str, bytes: &[u8]) {
        send_raw_payload(player, channel, bytes);
    }

    /// Broadcasts raw custom payload bytes on `channel` to every online player in this world.
    pub fn broadcast_guildmark_channel(&self, channel: &str, bytes: &[u8]) {
        let pkt = CCustomPayload::new(channel, bytes);
        for player in self.players.load().iter() {
            player.try_send_client_packet(&pkt);
            if let ClientPlatform::Java(ref java_client) = *player.client {
                java_client.flush_channel();
            }
        }
    }

    /// Broadcasts a one-shot `guildmark:audio_atmo` SFX cue to every online Java player.
    pub fn broadcast_guildmark_cue(&self, sound_event: &str, volume: f32) {
        let bytes = AudioAtmoS2C::PlayCue {
            sound_event: sound_event.to_owned(),
            volume,
            pitch: 1.0,
            pos: None,
        }
        .encode();
        self.broadcast_guildmark_channel(CHANNEL_AUDIO_ATMO, &bytes);
    }

    /// Broadcasts a `guildmark:audio_atmo` music override (or clears it when `None`) to all players.
    pub fn broadcast_guildmark_music(&self, music_key: Option<&str>, fade_seconds: f32) {
        let bytes = AudioAtmoS2C::MusicOverride {
            music_key: music_key.map(ToOwned::to_owned),
            fade_seconds,
        }
        .encode();
        self.broadcast_guildmark_channel(CHANNEL_AUDIO_ATMO, &bytes);
    }

    fn find_player_by_uuid_str(&self, uuid_str: &str) -> Option<Arc<Player>> {
        let parsed = Uuid::parse_str(uuid_str).ok()?;
        self.players
            .load()
            .iter()
            .find(|p| p.gameprofile.id == parsed)
            .cloned()
    }

    /// Builds a live `punypumpkin:continental_lod` v3 handshake using authoritative
    /// `GuildmarkServer::world_era()` and `built_wonders_mask()`.
    #[must_use]
    pub fn live_continental_lod_handshake(&self) -> ContinentalLodHandshake {
        let (era, mask) = self.guildmark_server.as_ref().map_or_else(
            || {
                let snap = self.level.guildmark_snapshot;
                (snap.world_era, snap.built_wonders_mask)
            },
            |gm| (gm.world_era(), gm.built_wonders_mask()),
        );
        ContinentalLodHandshake::new(
            self.level.guildmark_snapshot.version(),
            self.level.seed.0,
            self.dimension.min_y,
            self.dimension.height,
            era,
            mask,
        )
    }

    /// Immediately broadcasts updated `punypumpkin:continental_lod` v3 to ALL online Java players
    /// so `PunyHorizon` refreshes the 256-chunk far-LOD horizon live!
    pub fn broadcast_live_continental_lod(&self) {
        if self.dimension != Dimension::OVERWORLD || self.is_flat() {
            return;
        }
        let hs = self.live_continental_lod_handshake();
        self.guildmark_rpg
            .last_lod_era
            .store(hs.world_era, Ordering::Relaxed);
        self.guildmark_rpg
            .last_lod_wonders_mask
            .store(hs.built_wonders_mask, Ordering::Relaxed);
        let payload = hs.encode_v3();
        self.broadcast_guildmark_channel(guildmark_world::CONTINENTAL_LOD_CHANNEL, &payload);
        info!(
            "Guildmark: Broadcast live continental_lod v3 (era={}, built_wonders_mask=0x{:016x})",
            hs.world_era, hs.built_wonders_mask
        );
    }

    fn current_marks_for(&self, uuid_str: &str) -> i64 {
        self.guildmark_server
            .as_ref()
            .and_then(|gm| gm.award_guild_marks(uuid_str, 0))
            .map_or(0, |(m, _)| m)
    }

    fn apply_marks_delta(&self, uuid_str: &str, delta: i64) {
        if delta == 0 {
            return;
        }
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        if let Some((_, vitals)) = gm_srv.award_guild_marks(uuid_str, delta)
            && let Some(p) = self.find_player_by_uuid_str(uuid_str)
        {
            self.send_guildmark_combat(&p, &vitals);
        }
    }

    fn build_player_pins(&self) -> WorldMapS2C {
        let players = self
            .players
            .load()
            .iter()
            .enumerate()
            .map(|(idx, p)| {
                let pos = p.position();
                guildmark_protocol::d2_contracts::MapPin {
                    pin_id: 900_000 + idx as u64,
                    owner_uuid: Some(p.gameprofile.id.to_string()),
                    kind: PinKind::Player,
                    x: pos.x.floor() as i32,
                    z: pos.z.floor() as i32,
                    color_rgb: 0x005C_8FD6,
                    label: p.gameprofile.name.clone(),
                    shared: true,
                }
            })
            .collect();
        WorldMapS2C::PlayerPinsUpdated { players }
    }

    fn nearest_village_id(&self, x: i32, z: i32) -> Option<i64> {
        let gm_srv = self.guildmark_server.as_ref()?;
        gm_srv.with_living_world(|lw| {
            let mut best: Option<(i64, i64)> = None;
            let count = lw.village_count() as i64;
            for vid in 1..=count.saturating_add(32) {
                if let Some(summary) = lw.village_summary(vid) {
                    let dx = i64::from(summary.x - x);
                    let dz = i64::from(summary.z - z);
                    let d2 = dx * dx + dz * dz;
                    if best.is_none_or(|(bd, _)| d2 < bd) {
                        best = Some((d2, vid));
                    }
                }
            }
            best.map(|(_, vid)| vid)
        })
    }

    fn is_chunk_loaded_for_block(&self, x: i32, z: i32) -> bool {
        self.level
            .is_chunk_loaded(&Vector2::new(x >> 4, z >> 4))
    }

    fn safe_surface_y_if_loaded(&self, x: i32, z: i32, fallback_y: i32) -> i32 {
        if self.is_chunk_loaded_for_block(x, z) {
            let top = self.get_top_block(Vector2::new(x, z));
            if top > self.dimension.min_y + 2 {
                return top;
            }
        }
        fallback_y
    }

    // ── Initial Login Sync (D2 + D3 + D4 + D5 + D6) ──────────────────────────────────────────────

    /// Sends complete initial Guildmark Slices D2–D6 synchronization packets right after a Java
    /// player finishes spawning into the Overworld.
    #[allow(clippy::too_many_lines)]
    pub fn send_guildmark_d2_d6_initial_sync(&self, player: &Player, pos: Vector3<f64>) {
        if self.dimension != Dimension::OVERWORLD || self.is_flat() {
            return;
        }
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let bx = pos.x.floor() as i32;
        let by = pos.y.floor() as i32;
        let bz = pos.z.floor() as i32;

        // Register display name for Co-Op party rosters & companions.
        gm_srv.with_story_mut(|s| s.set_player_name(&uuid_str, &player.gameprofile.name));

        // ── D2: Reveal spawn position, sync Guild Ledger & Shared Parchment World Map ──
        let (region_id, region_kind, region_name) = self
            .with_guildmark_world(|gm_world| gm_srv.sample_region_at(gm_world, bx, by, bz))
            .flatten()
            .unwrap_or_else(|| {
                let cx = block_to_macro(bx);
                let cz = block_to_macro(bz);
                let kind = RegionKind::Heartland;
                (
                    guildmark_world::region_cell_id(cx, cz, kind),
                    kind,
                    guildmark_world::region_name(
                        self.level.guildmark_snapshot.seed,
                        cx,
                        cz,
                        i32::from(kind as u8),
                        kind,
                    ),
                )
            });
        self.guildmark_rpg
            .last_fog_cell
            .insert(player.gameprofile.id, (bx.div_euclid(32), bz.div_euclid(32)));

        let reveal = gm_srv.with_contracts_mut(|c| {
            c.ensure_player_rank(&uuid_str);
            c.reveal_position(
                &uuid_str,
                &player.gameprofile.name,
                bx,
                bz,
                MAP_REVEAL_RADIUS_BLOCKS,
                region_id,
                region_kind,
                &region_name,
                by as i16,
                unix_now_secs(),
            )
        });
        let ledger_pkt = gm_srv.with_contracts(|c| c.build_ledger_sync(&uuid_str));
        self.send_guildmark_channel(player, CHANNEL_QUEST, &ledger_pkt.encode());

        let map_sync = gm_srv.with_contracts(|c| c.build_full_map_sync(&uuid_str));
        self.send_guildmark_channel(player, CHANNEL_WORLD_MAP, &map_sync.encode());
        if let Some(ref map_ev) = reveal.map_event {
            let bytes = map_ev.encode();
            for other in self.players.load().iter() {
                if other.gameprofile.id != player.gameprofile.id {
                    self.send_guildmark_channel(other, CHANNEL_WORLD_MAP, &bytes);
                }
            }
        }
        let pins_pkt = self.build_player_pins();
        self.broadcast_guildmark_channel(CHANNEL_WORLD_MAP, &pins_pkt.encode());

        // ── D3: Ensure nearby landmark village is registered & send nearby Village overview ──
        let nearby_site = self
            .with_guildmark_world(|gm_world| gm_world.nearby_landmarks(bx, bz))
            .unwrap_or(guildmark_world::NearbyLandmarks {
                nearest_capital: None,
                nearest_village: None,
                nearest_wardfire: None,
                nearest_wonder: None,
            });
        let seed = self.level.guildmark_snapshot.seed;
        let village_overview = gm_srv.with_living_world_mut(|lw| {
            let vid = nearby_site.nearest_village.map(|vsite| {
                let id = lw.register_village_site(vsite, seed);
                if id != 1 && lw.village_summary(1).is_some() {
                    let _ = lw.connect_villages_by_road(id, 1, true, 0.04);
                }
                id
            });
            let chosen_id = vid.or_else(|| (lw.village_count() > 0).then_some(1))?;
            lw.populate_default_townsfolk(chosen_id, seed);
            lw.build_village_overview(chosen_id)
        });
        if let Some(overview) = village_overview {
            self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &overview.encode());
        }

        // ── D4: Story, Factions, Companion, Party, Unclaimed Loot, Capital & Active Bosses ──
        self.send_story_full_sync(player, nearby_site.nearest_capital);

        // ── D5: Season, Charted Islands, Active Meal Buff, Abyss & Active Ships ──
        self.send_sea_full_sync(player);

        // ── D6: Living Empire / Era / Wonders Overview ──
        let empire_snap = gm_srv.empire_overview_snapshot(None);
        self.send_guildmark_channel(player, CHANNEL_EMPIRE, &empire_snap.encode());
    }

    fn send_story_full_sync(&self, player: &Player, nearest_capital: Option<CapitalSite>) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();

        let (factions, companion, party, hollow_crown, loot_drops, capital_pkt, active_bosses) =
            gm_srv.with_story_mut(|s| {
                let factions = StoryS2C::FactionStandingsSync {
                    standings: s.faction_standings_for(&uuid_str),
                    sfx_cue: None,
                };
                let companion = StoryS2C::CompanionRosterSync {
                    active: s.active_companion(&uuid_str),
                    roster: s.companion_roster_for(&uuid_str),
                    bark_line: None,
                    sfx_cue: None,
                };
                let party = StoryS2C::PartyRosterSync {
                    roster: s.party_roster_for(&uuid_str),
                };
                let hollow_crown = StoryS2C::HollowCrownSync {
                    progress: s.hollow_crown_progress(),
                    chapter_banner_title: None,
                    chapter_banner_subtitle: None,
                    sfx_cue: None,
                };
                let loot_drops: Vec<StoryS2C> = s
                    .unclaimed_loot_for(&uuid_str)
                    .into_iter()
                    .map(|drop| StoryS2C::BossLootDropped { drop })
                    .collect();
                let capital_pkt = nearest_capital.map(|site| {
                    let layout = s.ensure_capital_for_site(site);
                    StoryS2C::CapitalLayoutSync {
                        layout: layout.to_wire_summary(),
                    }
                });
                let mut bosses = Vec::new();
                for entry in &self.guildmark_rpg.boss_entity_to_encounter {
                    if let Some(enc) = s.encounter(*entry.value())
                        && !enc.slain
                    {
                        bosses.push(StoryS2C::BossEncounterSync {
                            boss: enc.to_boss_bar(),
                            music_key: enc.kind.music_key(enc.phase).map(ToOwned::to_owned),
                            sfx_cue: None,
                        });
                    }
                }
                (
                    factions,
                    companion,
                    party,
                    hollow_crown,
                    loot_drops,
                    capital_pkt,
                    bosses,
                )
            });

        self.send_guildmark_channel(player, CHANNEL_STORY, &factions.encode());
        self.send_guildmark_channel(player, CHANNEL_STORY, &companion.encode());
        self.send_guildmark_channel(player, CHANNEL_STORY, &party.encode());
        self.send_guildmark_channel(player, CHANNEL_STORY, &hollow_crown.encode());
        for drop_pkt in loot_drops {
            self.send_guildmark_channel(player, CHANNEL_STORY, &drop_pkt.encode());
        }
        if let Some(cap_pkt) = capital_pkt {
            self.send_guildmark_channel(player, CHANNEL_STORY, &cap_pkt.encode());
        }
        for boss_pkt in active_bosses {
            self.send_guildmark_channel(player, CHANNEL_STORY, &boss_pkt.encode());
        }
    }

    fn send_sea_full_sync(&self, player: &Player) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let ship_ids = self.guildmark_rpg.ship_ids_snapshot();

        let (season, islands, meal, abyss, ships) = gm_srv.with_sea(|sea| {
            let season = SeaS2C::SeasonSync {
                state: sea.season_snapshot(),
                season_changed: false,
            };
            let islands = SeaS2C::ChartedIslandsSync(sea.charted_islands());
            let meal = SeaS2C::MealBuffSync {
                active_buff: sea.active_meal_buff(&uuid_str).cloned(),
                winter_chilled: false,
            };
            let abyss = SeaS2C::AbyssSync {
                progress: sea.abyss_snapshot(Some(&uuid_str)),
                event_message: None,
            };
            let ships: Vec<SeaS2C> = ship_ids
                .iter()
                .filter_map(|&id| sea.ship_kinematics(id).map(SeaS2C::ShipSync))
                .collect();
            (season, islands, meal, abyss, ships)
        });

        self.send_guildmark_channel(player, CHANNEL_SEA, &season.encode());
        self.send_guildmark_channel(player, CHANNEL_SEA, &islands.encode());
        self.send_guildmark_channel(player, CHANNEL_SEA, &meal.encode());
        self.send_guildmark_channel(player, CHANNEL_SEA, &abyss.encode());
        for ship_pkt in ships {
            self.send_guildmark_channel(player, CHANNEL_SEA, &ship_pkt.encode());
        }
    }

    // ── 20 Hz Authoritative RPG Tick (D2 + D3 + D4 + D5 + D6) ────────────────────────────────────

    /// Advances all Slice D2–D6 systems cleanly inside `World::tick` while keeping steady-state
    /// overhead well below `0.05 ms/tick`.
    #[allow(clippy::too_many_lines)]
    pub fn tick_guildmark_rpg(self: &Arc<Self>, players: &[Arc<Player>]) {
        if self.dimension != Dimension::OVERWORLD || self.is_flat() {
            return;
        }
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        if gm_srv.is_solo_paused() {
            return;
        }

        let tick = self
            .guildmark_rpg
            .tick_counter
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let world_age = self.get_world_age() as u64;
        let time_of_day = self.get_time_of_day();
        let day_time_ticks = time_of_day.rem_euclid(24_000) as u32;

        // ── D3: Off-screen 300-village staggered simulation (<0.01 ms/tick, zero allocs) ──
        let season_snap = gm_srv.with_sea(guildmark_server::d5_sea::SeaAndSeasonEngine::season_snapshot);
        let _offscreen_stats = gm_srv.living_world_tick_offscreen(
            world_age,
            day_time_ticks,
            season_snap.season as u8,
            season_snap.day_in_season,
            season_snap.season_length_days,
        );

        // ── D5: 20 Hz Multi-Crew Ships, Water Kinematics, Lockstep Crew Sync, Meals & Seasons ──
        let (rain_level, thunder_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (weather.rain_level, weather.thunder_level)
        };
        gm_srv.with_sea_mut(|sea| sea.set_weather(rain_level, thunder_level));
        let sea_out = gm_srv.sea_tick_20hz(|x, z| self.sample_sea_water(x, z));

        for ship_pkt in sea_out.ship_syncs {
            let should_send = match &ship_pkt {
                SeaS2C::ShipSync(kin) => {
                    kin.speed_bpt.abs() > 1.0e-4
                        || kin.yaw_rate_deg.abs() > 1.0e-4
                        || tick.is_multiple_of(10)
                }
                _ => true,
            };
            if should_send {
                self.broadcast_guildmark_channel(CHANNEL_SEA, &ship_pkt.encode());
            }
        }
        // Lockstep Co-Op crew teleport to exact authoritative deck seat positions!
        if !sea_out.crew_positions.is_empty() {
            for player in players {
                let uuid_str = player.gameprofile.id.to_string();
                if let Some(&[cx, cy, cz]) = sea_out.crew_positions.get(&uuid_str) {
                    let cur = player.position();
                    let dx = cur.x - cx;
                    let dy = cur.y - cy;
                    let dz = cur.z - cz;
                    if dx * dx + dy * dy + dz * dz > 0.0025 {
                        player.request_teleport(
                            Vector3::new(cx, cy, cz),
                            player.living_entity.entity.yaw.load(),
                            player.living_entity.entity.pitch.load(),
                        );
                    }
                }
            }
        }
        for isl_pkt in sea_out.discovered_islands {
            self.broadcast_guildmark_channel(CHANNEL_SEA, &isl_pkt.encode());
        }
        for alert_pkt in sea_out.sea_alerts {
            self.broadcast_guildmark_channel(CHANNEL_SEA, &alert_pkt.encode());
        }
        for rem_pkt in sea_out.removed_ships {
            if let SeaS2C::ShipRemoved { ship_id, .. } = rem_pkt {
                self.guildmark_rpg.untrack_ship(ship_id);
            }
            self.broadcast_guildmark_channel(CHANNEL_SEA, &rem_pkt.encode());
        }
        for veh_pkt in sea_out.vehicle_syncs {
            self.broadcast_guildmark_channel(CHANNEL_SEA, &veh_pkt.encode());
        }
        for (uid, meal_pkt) in sea_out.meal_updates {
            if let Some(p) = self.find_player_by_uuid_str(&uid) {
                self.send_guildmark_channel(&p, CHANNEL_SEA, &meal_pkt.encode());
            }
        }
        if let Some(season_pkt) = sea_out.season_update {
            self.broadcast_guildmark_channel(CHANNEL_SEA, &season_pkt.encode());
        }
        if let Some(abyss_pkt) = sea_out.abyss_update {
            self.broadcast_guildmark_channel(CHANNEL_SEA, &abyss_pkt.encode());
        }
        for cue in sea_out.sfx_cues {
            self.broadcast_guildmark_cue(cue, 0.85);
        }

        // ── D4: 20 Hz Boss Stagger & Telegraph Tick ──
        if !self.guildmark_rpg.boss_entity_to_encounter.is_empty() {
            let boss_updates = gm_srv.with_story_mut(|s| s.tick_boss_encounters(world_age));
            for pkt in boss_updates {
                self.broadcast_guildmark_channel(CHANNEL_STORY, &pkt.encode());
            }
        }

        // ── D2: Player Fog-of-War & Region Exploration Reveal (O(1) 32-block cell boundary check) ──
        if !players.is_empty() {
            let now_secs = unix_now_secs();
            for player in players {
                let pos = player.position();
                let bx = pos.x.floor() as i32;
                let by = pos.y.floor() as i32;
                let bz = pos.z.floor() as i32;
                let cell = (bx.div_euclid(32), bz.div_euclid(32));
                let moved_cell = self
                    .guildmark_rpg
                    .last_fog_cell
                    .get(&player.gameprofile.id)
                    .is_none_or(|prev| *prev != cell);
                if moved_cell {
                    self.guildmark_rpg
                        .last_fog_cell
                        .insert(player.gameprofile.id, cell);
                    let region_opt = self
                        .with_guildmark_world(|gm_world| {
                            gm_srv.sample_region_at(gm_world, bx, by, bz)
                        })
                        .flatten();
                    if let Some((region_id, kind, rname)) = region_opt {
                        let uuid_str = player.gameprofile.id.to_string();
                        let outcome = gm_srv.with_contracts_mut(|c| {
                            c.reveal_position(
                                &uuid_str,
                                &player.gameprofile.name,
                                bx,
                                bz,
                                MAP_REVEAL_RADIUS_BLOCKS,
                                region_id,
                                kind,
                                &rname,
                                by as i16,
                                now_secs,
                            )
                        });
                        if let Some(map_ev) = outcome.map_event {
                            // Shared Chronicle Parchment Map: broadcast newly revealed tiles to ALL!
                            self.broadcast_guildmark_channel(CHANNEL_WORLD_MAP, &map_ev.encode());
                        }
                        if let Some(tale_ev) = outcome.tale_event {
                            self.send_guildmark_channel(player, CHANNEL_QUEST, &tale_ev.encode());
                        }
                        if let Some(amb_ev) = outcome.ambience_event {
                            self.send_guildmark_channel(player, CHANNEL_QUEST, &amb_ev.encode());
                        }
                    }
                }
            }
        }

        // ── 1 Hz Periodic Housekeeping: Village/Capital Materialization, Boss Co-Op Scaling, Lamps, Outer Sea ──
        if tick.is_multiple_of(20) {
            self.tick_guildmark_1hz(players, time_of_day);
        }

        // ── 0.5 Hz Co-Op Live Player Pins on Shared Parchment Map ──
        if tick.is_multiple_of(40) && !players.is_empty() {
            let pins = self.build_player_pins();
            self.broadcast_guildmark_channel(CHANNEL_WORLD_MAP, &pins.encode());
        }

        // ── D6: Daily Living Empire Tick (Taxes, Vassal Tributes, War Fronts) ──
        let current_day = (world_age / 24_000).max(1) as i64;
        let prev_day = self.guildmark_rpg.last_empire_day.load(Ordering::Relaxed);
        if prev_day == 0 {
            self.guildmark_rpg
                .last_empire_day
                .store(current_day, Ordering::Relaxed);
        } else if current_day > prev_day {
            self.guildmark_rpg
                .last_empire_day
                .store(current_day, Ordering::Relaxed);
            match gm_srv.empire_tick_day(current_day) {
                Ok(events) => {
                    for ev in events {
                        self.broadcast_guildmark_channel(CHANNEL_EMPIRE, &ev.encode());
                    }
                }
                Err(err) => warn!("Guildmark empire_tick_day failed: {err}"),
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn tick_guildmark_1hz(self: &Arc<Self>, players: &[Arc<Player>], time_of_day: i64) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };

        // 1. D2 Ambient street-lamp dusk/dawn transition batch.
        let lamp_updates = gm_srv.with_contracts_mut(|c| c.tick_lamps(time_of_day));
        if !lamp_updates.is_empty() {
            let pkt = QuestS2C::LampAndAmbience {
                lamps: lamp_updates,
                ambience: None,
            };
            self.broadcast_guildmark_channel(CHANNEL_QUEST, &pkt.encode());
        }

        // 2. D4 Live Co-Op Field Boss HP Scaling (`1 + 0.45 * (n - 1)`) as players join/leave range!
        if !self.guildmark_rpg.boss_entity_to_encounter.is_empty() {
            let entries: Vec<(i32, i64)> = self
                .guildmark_rpg
                .boss_entity_to_encounter
                .iter()
                .map(|e| (*e.key(), *e.value()))
                .collect();
            for (entity_id, encounter_id) in entries {
                let Some(ent) = self.get_entity_by_id(entity_id) else {
                    continue;
                };
                let bpos = ent.get_entity().pos.load();
                let nearby_uuids: Vec<String> = players
                    .iter()
                    .filter(|p| p.position().squared_distance_to_vec(&bpos) <= 64.0 * 64.0)
                    .map(|p| p.gameprofile.id.to_string())
                    .collect();
                if let Some(sync_pkt) = gm_srv
                    .with_story_mut(|s| s.sync_boss_nearby_players(encounter_id, &nearby_uuids))
                {
                    if let StoryS2C::BossEncounterSync { ref boss, .. } = sync_pkt
                        && let Some(living) = ent.get_living_entity()
                    {
                        living.set_max_health(boss.max_hp);
                        living.set_health(boss.hp.min(boss.max_hp));
                    }
                    self.broadcast_guildmark_channel(CHANNEL_STORY, &sync_pkt.encode());
                }
            }
        }

        // 3. Per-player proximity checks: D3 Village materialization, D4 Capital materialization, D5 Outer Sea islands.
        let seed = self.level.guildmark_snapshot.seed;
        for player in players {
            let pos = player.position();
            let bx = pos.x.floor() as i32;
            let bz = pos.z.floor() as i32;
            let cx = bx >> 4;
            let cz = bz >> 4;

            // D3: Check nearby chunks for villages to materialize idempotently.
            let mut to_materialize: Vec<VillageMaterializationDescriptor> = Vec::new();
            gm_srv.with_living_world_mut(|lw| {
                let descs = lw.materialize_chunk_villages(cx, cz);
                for d in descs {
                    let already = self
                        .guildmark_rpg
                        .materialized_villages
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains(&d.village_id);
                    if !already {
                        lw.populate_default_townsfolk(d.village_id, seed);
                        if let Some(full) = lw.materialize_village(d.village_id) {
                            to_materialize.push(full);
                        }
                    }
                }
            });
            for desc in to_materialize {
                self.materialize_village_in_world(&desc);
            }

            // D4: Check nearby Walled Capital sites for deterministic landmark materialization.
            if let Some(cap_site) = self
                .with_guildmark_world(|gm_world| gm_world.nearby_landmarks(bx, bz).nearest_capital)
                .flatten()
            {
                let dx = f64::from(cap_site.x - bx);
                let dz = f64::from(cap_site.z - bz);
                if dx * dx + dz * dz <= 256.0 * 256.0 {
                    let layout = gm_srv.with_story_mut(|s| s.ensure_capital_for_site(cap_site).clone());
                    self.materialize_capital_in_world(&layout);
                    // Discover district when player steps near it.
                    for dist in &layout.districts {
                        let ddx = f64::from(dist.center_x - bx);
                        let ddz = f64::from(dist.center_z - bz);
                        let r = f64::from(dist.radius.max(32));
                        if ddx * ddx + ddz * ddz <= r * r
                            && let Some(pkt) = gm_srv.with_story_mut(|s| {
                                s.discover_capital_district(layout.capital_id, dist.kind)
                            })
                        {
                            self.broadcast_guildmark_channel(CHANNEL_STORY, &pkt.encode());
                        }
                    }
                }
            }

            // D5: Discover Tier 3 Outer Sea islands when sailing or swimming past warped_radius >= 3000.
            let uuid_str = player.gameprofile.id.to_string();
            let found_islands =
                gm_srv.with_sea_mut(|sea| sea.discover_islands_near(pos.x, pos.z, &uuid_str));
            for isl in found_islands {
                let cue = isl.kind.discovery_sfx();
                self.broadcast_guildmark_channel(
                    CHANNEL_SEA,
                    &SeaS2C::IslandDiscovered(isl).encode(),
                );
                self.broadcast_guildmark_cue(cue, 0.9);
            }
        }
    }

    fn sample_sea_water(&self, x: f64, z: f64) -> WaterSample {
        fn is_navigable_water(b: &Block) -> bool {
            b == &Block::WATER
                || b == &Block::KELP
                || b == &Block::KELP_PLANT
                || b == &Block::SEAGRASS
                || b == &Block::TALL_SEAGRASS
                || b == &Block::BUBBLE_COLUMN
        }
        fn is_open_air(b: &Block) -> bool {
            b == &Block::AIR || b == &Block::CAVE_AIR || b == &Block::VOID_AIR
        }

        let bx = x.floor() as i32;
        let bz = z.floor() as i32;
        let sea_y = self.sea_level;

        if self.is_chunk_loaded_for_block(bx, bz) {
            let at_sea = self.get_block(&BlockPos::new(bx, sea_y, bz));
            let top_water_y = if is_navigable_water(at_sea) {
                sea_y
            } else {
                let below_sea = self.get_block(&BlockPos::new(bx, sea_y - 1, bz));
                if is_navigable_water(below_sea) {
                    sea_y - 1
                } else {
                    return WaterSample {
                        surface_y: f64::from(sea_y),
                        depth_blocks: 0,
                        blocked: true,
                    };
                }
            };
            let above = self.get_block(&BlockPos::new(bx, top_water_y + 1, bz));
            let blocked = !is_open_air(above) && !is_navigable_water(above);
            let mut depth = 0u8;
            for dy in 0..16 {
                let b = self.get_block(&BlockPos::new(bx, top_water_y - dy, bz));
                if is_navigable_water(b) {
                    depth = depth.saturating_add(1);
                } else {
                    break;
                }
            }
            return WaterSample {
                surface_y: f64::from(top_water_y) + 0.85,
                depth_blocks: depth,
                blocked,
            };
        }

        // Unloaded chunk fallback: fast analytical GuildmarkWorld surface probe (zero chunk stall).
        self.with_guildmark_world(|gm_world| {
            let col = gm_world.sample_column_fast_lod(bx, bz);
            let surf = col.rtf.surface_y;
            if surf < sea_y {
                WaterSample {
                    surface_y: f64::from(sea_y - 1) + 0.85,
                    depth_blocks: (sea_y - surf).clamp(1, 32) as u8,
                    blocked: false,
                }
            } else {
                WaterSample {
                    surface_y: f64::from(sea_y),
                    depth_blocks: 0,
                    blocked: true,
                }
            }
        })
        .unwrap_or_default()
    }

    // ── Channel Dispatchers (D2, D3, D4, D5, D6) ─────────────────────────────────────────────────

    /// Dispatches incoming `guildmark:quest` (`QuestC2S`) packets.
    #[allow(clippy::too_many_lines)]
    pub fn handle_guildmark_quest_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = QuestC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let pos = player.position();
        let world_age = self.get_world_age();

        match msg {
            QuestC2S::RequestBoard {
                board_id,
                world_x,
                world_z,
            } => {
                let board_name = gm_srv
                    .with_living_world(|lw| lw.village_summary(board_id).map(|v| format!("{} Guild Board", v.name)))
                    .or_else(|| {
                        self.with_guildmark_world(|gm_world| {
                            gm_srv
                                .sample_region_at(gm_world, world_x, pos.y.floor() as i32, world_z)
                                .map(|(_, _, rname)| format!("{rname} Guild Board"))
                        })
                        .flatten()
                    })
                    .unwrap_or_else(|| "Wayfarer's Guild Board".to_owned());
                let listings = gm_srv.with_contracts_mut(|c| {
                    c.generate_board_offers(board_id, &board_name, world_x, world_z, 6, &uuid_str)
                });
                self.send_guildmark_channel(player, CHANNEL_QUEST, &listings.encode());
            }
            QuestC2S::AcceptContract {
                board_id,
                offer_id,
                share_with_party,
            } => {
                let mut party_uuids: Vec<String> = Vec::new();
                if share_with_party {
                    if let Some(roster) = gm_srv.with_story(|s| s.party_roster_for(&uuid_str)) {
                        for m in roster.members {
                            if m.uuid != uuid_str {
                                party_uuids.push(m.uuid);
                            }
                        }
                    }
                    // Also include online Co-Op teammates within 128 blocks for seamless Co-Op play.
                    for p in self.players.load().iter() {
                        let uid = p.gameprofile.id.to_string();
                        if uid != uuid_str
                            && !party_uuids.contains(&uid)
                            && p.position().squared_distance_to_vec(&pos) <= 128.0 * 128.0
                        {
                            party_uuids.push(uid);
                        }
                    }
                }
                let party_refs: Vec<&str> = party_uuids.iter().map(String::as_str).collect();
                let res = gm_srv.with_contracts_mut(|c| {
                    c.accept_contract(
                        &uuid_str,
                        board_id,
                        offer_id,
                        share_with_party,
                        &party_refs,
                        world_age,
                    )
                });
                match res {
                    Ok(events) => {
                        for (recipient, pkt) in events {
                            if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                                self.send_guildmark_channel(&target, CHANNEL_QUEST, &pkt.encode());
                                self.send_guildmark_cue(&target, SFX_UI_SEAL, 0.85);
                            }
                        }
                        if let Err(err) = gm_srv.contracts_save() {
                            warn!("Guildmark contracts_save failed: {err}");
                        }
                    }
                    Err(reject) => {
                        self.send_guildmark_channel(player, CHANNEL_QUEST, &reject.encode());
                    }
                }
            }
            QuestC2S::AbandonContract { contract_id } => {
                let events = gm_srv.with_contracts_mut(|c| c.abandon_contract(&uuid_str, contract_id));
                for (recipient, pkt) in events {
                    if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                        self.send_guildmark_channel(&target, CHANNEL_QUEST, &pkt.encode());
                    }
                }
                let _ = gm_srv.contracts_save();
            }
            QuestC2S::TurnInContract {
                board_id,
                contract_id,
            } => {
                let online = self.players.load();
                let owned_locs: Vec<(String, [f64; 3])> = online
                    .iter()
                    .map(|p| {
                        let pp = p.position();
                        (p.gameprofile.id.to_string(), [pp.x, pp.y, pp.z])
                    })
                    .collect();
                let locs: Vec<PlayerLocation<'_>> = owned_locs
                    .iter()
                    .map(|(u, p)| PlayerLocation {
                        uuid: u.as_str(),
                        pos: *p,
                    })
                    .collect();

                let res = gm_srv.with_contracts_mut(|c| {
                    c.turn_in_contract(
                        &uuid_str,
                        board_id,
                        contract_id,
                        [pos.x, pos.y, pos.z],
                        &locs,
                        world_age,
                    )
                });
                match res {
                    Ok(events) => {
                        let current_day = (world_age / 24_000).max(1);
                        for (recipient, pkt) in events {
                            if let QuestS2C::ContractCompleted {
                                ref payout,
                                ref sfx_cue,
                                ..
                            } = pkt
                            {
                                // Synchronize authoritative Guild Marks purse & companion deed!
                                self.apply_marks_delta(&recipient, i64::from(payout.marks_awarded));
                                if let Some(comp_pkt) = gm_srv.with_story_mut(|s| {
                                    s.record_companion_deed(
                                        &recipient,
                                        CompanionDeed::Contract,
                                        current_day,
                                    )
                                }) && let Some(target) = self.find_player_by_uuid_str(&recipient)
                                {
                                    self.send_guildmark_channel(
                                        &target,
                                        CHANNEL_STORY,
                                        &comp_pkt.encode(),
                                    );
                                }
                                if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                                    self.send_guildmark_cue(&target, sfx_cue, 0.9);
                                }
                            }
                            if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                                self.send_guildmark_channel(&target, CHANNEL_QUEST, &pkt.encode());
                            }
                        }
                        if let Err(err) = gm_srv.contracts_save() {
                            warn!("Guildmark contracts_save failed: {err}");
                        }
                    }
                    Err(reject) => {
                        self.send_guildmark_channel(player, CHANNEL_QUEST, &reject.encode());
                    }
                }
            }
            QuestC2S::PinContract {
                contract_id,
                pinned,
            } => {
                if let Some(pkt) =
                    gm_srv.with_contracts_mut(|c| c.pin_contract(&uuid_str, contract_id, pinned))
                {
                    self.send_guildmark_channel(player, CHANNEL_QUEST, &pkt.encode());
                    let _ = gm_srv.contracts_save();
                }
            }
            QuestC2S::RequestLedgerSync => {
                let pkt = gm_srv.with_contracts(|c| c.build_ledger_sync(&uuid_str));
                self.send_guildmark_channel(player, CHANNEL_QUEST, &pkt.encode());
            }
            QuestC2S::OpenRelicCache { rarity_floor } => {
                let pkt = gm_srv.with_contracts_mut(|c| c.open_relic_cache(&uuid_str, rarity_floor));
                if let QuestS2C::RelicAwarded { ref sfx_cue, .. } = pkt {
                    self.send_guildmark_cue(player, sfx_cue, 0.9);
                }
                self.send_guildmark_channel(player, CHANNEL_QUEST, &pkt.encode());
                let _ = gm_srv.contracts_save();
            }
            QuestC2S::ToggleLamp { pos: lpos, lit } => {
                let block = self.get_block(&BlockPos::new(lpos[0], lpos[1], lpos[2]));
                let soul = block == &Block::SOUL_LANTERN || block == &Block::SOUL_CAMPFIRE;
                let update =
                    gm_srv.with_contracts_mut(|c| c.register_or_toggle_lamp(lpos, soul, lit));
                let pkt = QuestS2C::LampAndAmbience {
                    lamps: vec![update],
                    ambience: None,
                };
                self.broadcast_guildmark_channel(CHANNEL_QUEST, &pkt.encode());
            }
        }
    }

    /// Dispatches incoming `guildmark:world_map` (`WorldMapC2S`) packets.
    pub fn handle_guildmark_world_map_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = WorldMapC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();

        match msg {
            WorldMapC2S::RequestFullSync => {
                let sync = gm_srv.with_contracts(|c| c.build_full_map_sync(&uuid_str));
                self.send_guildmark_channel(player, CHANNEL_WORLD_MAP, &sync.encode());
                let pins = self.build_player_pins();
                self.send_guildmark_channel(player, CHANNEL_WORLD_MAP, &pins.encode());
            }
            WorldMapC2S::PlacePin {
                kind,
                x,
                z,
                color_rgb,
                label,
                shared,
            } => {
                let pkt = gm_srv.with_contracts_mut(|c| {
                    c.place_pin(&uuid_str, kind, x, z, color_rgb, label, shared)
                });
                if shared {
                    self.broadcast_guildmark_channel(CHANNEL_WORLD_MAP, &pkt.encode());
                } else {
                    self.send_guildmark_channel(player, CHANNEL_WORLD_MAP, &pkt.encode());
                }
                let _ = gm_srv.contracts_save();
            }
            WorldMapC2S::RemovePin { pin_id } => {
                if let Some(pkt) = gm_srv.with_contracts_mut(|c| c.remove_pin(&uuid_str, pin_id)) {
                    self.broadcast_guildmark_channel(CHANNEL_WORLD_MAP, &pkt.encode());
                    let _ = gm_srv.contracts_save();
                }
            }
            WorldMapC2S::RenamePin { pin_id, label } => {
                if let Some(pkt) =
                    gm_srv.with_contracts_mut(|c| c.rename_pin(&uuid_str, pin_id, label))
                {
                    self.broadcast_guildmark_channel(CHANNEL_WORLD_MAP, &pkt.encode());
                    let _ = gm_srv.contracts_save();
                }
            }
            WorldMapC2S::SetMapOpen { open } => {
                self.send_guildmark_cue(
                    player,
                    if open { SFX_UI_PAGE } else { SFX_UI_CLOSE },
                    0.75,
                );
                if open {
                    let pins = self.build_player_pins();
                    self.send_guildmark_channel(player, CHANNEL_WORLD_MAP, &pins.encode());
                }
            }
        }
    }

    /// Dispatches incoming `guildmark:dialogue` (`DialogueC2S`) packets (Voiced Townsfolk & Co-Op Votes).
    pub fn handle_guildmark_dialogue_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = DialogueC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let day_time_ticks = self.get_time_of_day().rem_euclid(24_000) as u32;

        match msg {
            DialogueC2S::Open {
                entity_id,
                village_id,
            } => {
                let (resolved_vid, resolved_eid) = self
                    .guildmark_rpg
                    .spawned_townsfolk_map
                    .get(&entity_id)
                    .map_or((village_id, entity_id), |m| *m);
                self.open_townsfolk_dialogue_for(
                    player,
                    resolved_vid,
                    resolved_eid,
                    day_time_ticks,
                );
            }
            DialogueC2S::ObserveSession { session_id, join } => {
                if let Some(pkt) = gm_srv
                    .with_living_world_mut(|lw| lw.set_dialogue_observer(session_id, &uuid_str, join))
                {
                    self.send_guildmark_channel(player, CHANNEL_DIALOGUE, &pkt.encode());
                }
            }
            DialogueC2S::CastPartyVote {
                session_id,
                serial,
                choice_id,
            } => {
                if let Some(out) = gm_srv.with_living_world_mut(|lw| {
                    lw.cast_dialogue_vote(session_id, serial, &uuid_str, &choice_id)
                }) {
                    self.deliver_dialogue_action_outcome(player, out);
                }
            }
            DialogueC2S::PickChoice {
                session_id,
                serial,
                choice_id,
            } => {
                if let Some(out) = gm_srv.with_living_world_mut(|lw| {
                    lw.pick_dialogue_choice(session_id, serial, &uuid_str, &choice_id)
                }) {
                    self.deliver_dialogue_action_outcome(player, out);
                }
            }
            DialogueC2S::Close { session_id } => {
                let packets =
                    gm_srv.with_living_world_mut(|lw| lw.close_dialogue(session_id, "farewell"));
                for (recipient, pkt) in packets {
                    if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                        self.send_guildmark_channel(&target, CHANNEL_DIALOGUE, &pkt.encode());
                    }
                }
            }
        }
    }

    /// Right-click entity hook for materialized Townsfolk Villagers: opens voiced dialogue organically.
    pub fn try_open_townsfolk_dialogue(&self, player: &Player, world_entity_id: i32) -> bool {
        let Some(entry) = self.guildmark_rpg.spawned_townsfolk_map.get(&world_entity_id) else {
            return false;
        };
        let (village_id, npc_entity_id) = *entry;
        drop(entry);
        let day_time_ticks = self.get_time_of_day().rem_euclid(24_000) as u32;
        self.open_townsfolk_dialogue_for(player, village_id, npc_entity_id, day_time_ticks)
    }

    fn open_townsfolk_dialogue_for(
        &self,
        player: &Player,
        village_id: i64,
        npc_entity_id: i32,
        day_time_ticks: u32,
    ) -> bool {
        let Some(ref gm_srv) = self.guildmark_server else {
            return false;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let ppos = player.position();
        let observers: Vec<String> = self
            .players
            .load()
            .iter()
            .filter(|other| {
                other.gameprofile.id != player.gameprofile.id
                    && other.position().squared_distance_to_vec(&ppos) <= 24.0 * 24.0
            })
            .map(|other| other.gameprofile.id.to_string())
            .collect();
        let seed = self.level.guildmark_snapshot.seed;

        let outcome = gm_srv.with_living_world_mut(|lw| {
            lw.populate_default_townsfolk(village_id, seed);
            let mut eid = npc_entity_id;
            if eid <= 0
                && let Some(desc) = lw.materialize_village(village_id)
                && let Some(first) = desc.townsfolk.first()
            {
                eid = first.entity_id;
            }
            lw.open_dialogue(&uuid_str, village_id, eid, &observers, day_time_ticks)
        });
        let Some(out) = outcome else {
            return false;
        };
        for (recipient, pkt) in out.packets {
            if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                self.send_guildmark_channel(&target, CHANNEL_DIALOGUE, &pkt.encode());
            }
        }
        true
    }

    fn deliver_dialogue_action_outcome(
        &self,
        actor: &Player,
        out: guildmark_server::d3_world::DialogueActionOutcome,
    ) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        for (recipient, pkt) in out.packets {
            if let Some(target) = self.find_player_by_uuid_str(&recipient) {
                self.send_guildmark_channel(&target, CHANNEL_DIALOGUE, &pkt.encode());
            }
        }
        if let Some(vid) = out.open_market_village_id {
            let marks = self.current_marks_for(&actor.gameprofile.id.to_string());
            if let Some(mkt) = gm_srv.with_living_world(|lw| lw.build_market_snapshot(vid, marks)) {
                self.send_guildmark_channel(actor, CHANNEL_SETTLEMENT, &mkt.encode());
            }
        }
        if let Some(vid) = out.open_coach_village_id {
            let stops = gm_srv.with_living_world(|lw| lw.coach_stops(vid));
            let pkt = SettlementS2C::CoachStops {
                from_village_id: vid,
                stops,
            };
            self.send_guildmark_channel(actor, CHANNEL_SETTLEMENT, &pkt.encode());
        }
    }

    /// Dispatches incoming `guildmark:settlement` (`SettlementC2S`) packets.
    #[allow(clippy::too_many_lines)]
    pub fn handle_guildmark_settlement_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = SettlementC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let pos = player.position();
        let world_age = self.get_world_age() as u64;
        let seed = self.level.guildmark_snapshot.seed;

        match msg {
            SettlementC2S::RequestVillageSummary { village_id } => {
                let vid = if village_id <= 0 {
                    self.nearest_village_id(pos.x.floor() as i32, pos.z.floor() as i32)
                        .unwrap_or(1)
                } else {
                    village_id
                };
                let overview = gm_srv.with_living_world_mut(|lw| {
                    lw.populate_default_townsfolk(vid, seed);
                    lw.build_village_overview(vid)
                });
                if let Some(pkt) = overview {
                    self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                }
            }
            SettlementC2S::RequestMarket { village_id } => {
                let marks = self.current_marks_for(&uuid_str);
                if let Some(pkt) =
                    gm_srv.with_living_world(|lw| lw.build_market_snapshot(village_id, marks))
                {
                    self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                }
            }
            SettlementC2S::TradeBuy {
                village_id,
                good,
                lots,
            } => {
                let start_marks = self.current_marks_for(&uuid_str);
                let mut marks = start_marks;
                let pkt = gm_srv.with_living_world_mut(|lw| {
                    lw.execute_trade_buy(village_id, good, lots, &mut marks)
                });
                let delta = marks - start_marks;
                self.apply_marks_delta(&uuid_str, delta);
                if let SettlementS2C::TradeResult {
                    sfx_cue: Some(ref cue),
                    ..
                } = pkt
                {
                    self.send_guildmark_cue(player, cue, 0.85);
                }
                self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                let _ = gm_srv.living_world_save();
            }
            SettlementC2S::TradeSell {
                village_id,
                good,
                lots,
            } => {
                let start_marks = self.current_marks_for(&uuid_str);
                let mut marks = start_marks;
                let pkt = gm_srv.with_living_world_mut(|lw| {
                    lw.execute_trade_sell(village_id, good, lots, &mut marks)
                });
                let delta = marks - start_marks;
                self.apply_marks_delta(&uuid_str, delta);
                if let SettlementS2C::TradeResult {
                    sfx_cue: Some(ref cue),
                    ..
                } = pkt
                {
                    self.send_guildmark_cue(player, cue, 0.85);
                }
                self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                let _ = gm_srv.living_world_save();
            }
            SettlementC2S::RequestCoachStops { village_id } => {
                let stops = gm_srv.with_living_world(|lw| lw.coach_stops(village_id));
                let pkt = SettlementS2C::CoachStops {
                    from_village_id: village_id,
                    stops,
                };
                self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
            }
            SettlementC2S::RideCoach {
                from_village_id,
                road_id,
                dest_x,
                dest_z,
            } => {
                let nearby_mates: Vec<String> = self
                    .players
                    .load()
                    .iter()
                    .filter(|other| {
                        other.gameprofile.id != player.gameprofile.id
                            && other.position().squared_distance_to_vec(&pos) <= 24.0 * 24.0
                    })
                    .map(|other| other.gameprofile.id.to_string())
                    .collect();
                let start_marks = self.current_marks_for(&uuid_str);
                let mut marks = start_marks;
                let req = CoachRideRequest {
                    player_uuid: &uuid_str,
                    player_name: &player.gameprofile.name,
                    from_village_id,
                    road_id,
                    dest_x,
                    dest_z,
                    origin_pos: [
                        pos.x.floor() as i32,
                        pos.y.floor() as i32,
                        pos.z.floor() as i32,
                    ],
                    is_alive: !player.living_entity.dead.load(Ordering::Relaxed),
                    is_mounted: player.living_entity.entity.has_vehicle(),
                    is_escorting: false,
                };
                let outcome = gm_srv.with_living_world_mut(|lw| {
                    lw.validate_and_ride_coach(req, &mut marks, &nearby_mates, world_age)
                });
                self.apply_marks_delta(&uuid_str, marks - start_marks);

                if let SettlementS2C::CoachTravelResult {
                    accepted,
                    dest_pos,
                    ref sfx_cue,
                    ..
                } = outcome.travel_result
                {
                    if let Some(cue) = sfx_cue {
                        self.send_guildmark_cue(player, cue, 0.9);
                    }
                    if accepted {
                        let ty = self.safe_surface_y_if_loaded(dest_pos[0], dest_pos[2], dest_pos[1]);
                        player.request_teleport(
                            Vector3::new(
                                f64::from(dest_pos[0]) + 0.5,
                                f64::from(ty + 1),
                                f64::from(dest_pos[2]) + 0.5,
                            ),
                            player.living_entity.entity.yaw.load(),
                            player.living_entity.entity.pitch.load(),
                        );
                    }
                }
                self.send_guildmark_channel(
                    player,
                    CHANNEL_SETTLEMENT,
                    &outcome.travel_result.encode(),
                );
                for (mate_uuid, offer_pkt) in outcome.party_offers {
                    if let Some(mate) = self.find_player_by_uuid_str(&mate_uuid) {
                        self.send_guildmark_channel(&mate, CHANNEL_SETTLEMENT, &offer_pkt.encode());
                    }
                }
            }
            SettlementC2S::FollowPartyCoach => {
                let start_marks = self.current_marks_for(&uuid_str);
                let mut marks = start_marks;
                let pkt = gm_srv.with_living_world_mut(|lw| {
                    lw.follow_party_coach(
                        &uuid_str,
                        [
                            pos.x.floor() as i32,
                            pos.y.floor() as i32,
                            pos.z.floor() as i32,
                        ],
                        player.living_entity.entity.has_vehicle(),
                        false,
                        &mut marks,
                        world_age,
                    )
                });
                self.apply_marks_delta(&uuid_str, marks - start_marks);
                if let SettlementS2C::CoachTravelResult {
                    accepted,
                    dest_pos,
                    ref sfx_cue,
                    ..
                } = pkt
                {
                    if let Some(cue) = sfx_cue {
                        self.send_guildmark_cue(player, cue, 0.9);
                    }
                    if accepted {
                        let ty = self.safe_surface_y_if_loaded(dest_pos[0], dest_pos[2], dest_pos[1]);
                        player.request_teleport(
                            Vector3::new(
                                f64::from(dest_pos[0]) + 0.5,
                                f64::from(ty + 1),
                                f64::from(dest_pos[2]) + 0.5,
                            ),
                            player.living_entity.entity.yaw.load(),
                            player.living_entity.entity.pitch.load(),
                        );
                    }
                }
                self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
            }
            SettlementC2S::ClaimHomestead {
                village_id,
                x,
                y,
                z,
                facing,
            } => {
                let start_marks = self.current_marks_for(&uuid_str);
                let mut marks = start_marks;
                let pkt = gm_srv.with_living_world_mut(|lw| {
                    lw.claim_homestead(&uuid_str, village_id, x, y, z, facing, &mut marks)
                });
                self.apply_marks_delta(&uuid_str, marks - start_marks);
                if let SettlementS2C::HomesteadUpdate {
                    accepted: true,
                    ref sfx_cue,
                    ..
                } = pkt
                {
                    if self.is_chunk_loaded_for_block(x, z) {
                        self.set_block_state(
                            &BlockPos::new(x, y, z),
                            Block::OAK_FENCE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                        self.set_block_state(
                            &BlockPos::new(x, y + 1, z),
                            Block::LANTERN.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    if let Some(cue) = sfx_cue {
                        self.send_guildmark_cue(player, cue, 0.9);
                    }
                }
                self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                let _ = gm_srv.living_world_save();
            }
            SettlementC2S::UpgradeHomestead {
                homestead_id,
                target_tier,
            } => {
                let start_marks = self.current_marks_for(&uuid_str);
                let mut marks = start_marks;
                let pkt = gm_srv.with_living_world_mut(|lw| {
                    lw.upgrade_homestead(&uuid_str, homestead_id, target_tier, &mut marks)
                });
                self.apply_marks_delta(&uuid_str, marks - start_marks);
                if let SettlementS2C::HomesteadUpdate {
                    sfx_cue: Some(ref cue),
                    ..
                } = pkt
                {
                    self.send_guildmark_cue(player, cue, 0.9);
                }
                self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                let _ = gm_srv.living_world_save();
            }
            SettlementC2S::SupplyHomestead {
                homestead_id,
                supply_units,
            } => {
                if let Some(pkt) = gm_srv.with_living_world_mut(|lw| {
                    lw.supply_homestead(&uuid_str, homestead_id, supply_units)
                }) {
                    self.send_guildmark_channel(player, CHANNEL_SETTLEMENT, &pkt.encode());
                    let _ = gm_srv.living_world_save();
                }
            }
        }
    }

    /// Dispatches incoming `guildmark:story` (`StoryC2S`) packets (Capitals, Lairs, Bosses, Factions, Companions, Party, Hollow Crown).
    #[allow(clippy::too_many_lines)]
    pub fn handle_guildmark_story_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = StoryC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let pos = player.position();
        let current_day = (self.get_world_age() / 24_000).max(1);

        match msg {
            StoryC2S::RequestCapitalSync { capital_id } => {
                let layout_opt = gm_srv.with_story(|s| s.capital(capital_id).cloned()).or_else(|| {
                    let cap_site = self
                        .with_guildmark_world(|gm_world| {
                            gm_world
                                .nearby_landmarks(pos.x.floor() as i32, pos.z.floor() as i32)
                                .nearest_capital
                        })
                        .flatten()?;
                    Some(gm_srv.with_story_mut(|s| s.ensure_capital_for_site(cap_site).clone()))
                });
                if let Some(layout) = layout_opt {
                    let pkt = StoryS2C::CapitalLayoutSync {
                        layout: layout.to_wire_summary(),
                    };
                    self.send_guildmark_channel(player, CHANNEL_STORY, &pkt.encode());
                }
            }
            StoryC2S::EnterLairRoom {
                lair_id,
                room_index,
            } => {
                if let Some(pkt) =
                    gm_srv.with_story_mut(|s| s.enter_lair_room(lair_id, room_index))
                {
                    if let StoryS2C::LairProgressSync {
                        sfx_cue: Some(ref cue),
                        ..
                    } = pkt
                    {
                        self.broadcast_guildmark_cue(cue, 0.9);
                    }
                    self.broadcast_guildmark_channel(CHANNEL_STORY, &pkt.encode());
                    let _ = gm_srv.story_save();
                }
            }
            StoryC2S::CrossLairMistGate { lair_id } => {
                if let Some((_opened, pkt)) =
                    gm_srv.with_story_mut(|s| s.cross_lair_mist_gate(lair_id))
                {
                    if let StoryS2C::LairProgressSync {
                        sfx_cue: Some(ref cue),
                        ..
                    } = pkt
                    {
                        self.broadcast_guildmark_cue(cue, 0.9);
                    }
                    self.broadcast_guildmark_channel(CHANNEL_STORY, &pkt.encode());
                    let _ = gm_srv.story_save();
                }
            }
            StoryC2S::ClaimBossLoot { drop_id } => {
                match gm_srv.with_story_mut(|s| s.claim_instanced_boss_loot(&uuid_str, drop_id)) {
                    Ok(pkt) => {
                        if let StoryS2C::BossLootClaimed {
                            guild_marks, xp, ..
                        } = pkt
                        {
                            self.apply_marks_delta(&uuid_str, guild_marks);
                            let rank = gm_srv.with_contracts_mut(|c| {
                                c.grant_guild_xp_and_marks(&uuid_str, 0, u64::from(xp))
                            });
                            self.send_guildmark_channel(
                                player,
                                CHANNEL_QUEST,
                                &QuestS2C::RankSync(rank).encode(),
                            );
                            self.send_guildmark_cue(player, SFX_MARKS_RECOVER, 0.95);
                        }
                        self.send_guildmark_channel(player, CHANNEL_STORY, &pkt.encode());
                        let _ = gm_srv.story_save();
                        let _ = gm_srv.contracts_save();
                    }
                    Err(err) => {
                        warn!("Guildmark ClaimBossLoot rejected for {}: {err:?}", player.gameprofile.name);
                    }
                }
            }
            StoryC2S::CompanionCommand {
                kind,
                command,
                pos: cmd_pos,
            } => {
                let pkt = gm_srv.with_story_mut(|s| {
                    s.handle_companion_command(&uuid_str, kind, command, cmd_pos, current_day)
                });
                if let StoryS2C::CompanionRosterSync {
                    sfx_cue: Some(ref cue),
                    ..
                } = pkt
                {
                    self.send_guildmark_cue(player, cue, 0.85);
                }
                self.send_guildmark_channel(player, CHANNEL_STORY, &pkt.encode());
                let _ = gm_srv.story_save();
            }
            StoryC2S::PartyAction {
                action,
                target_uuid,
            } => {
                let outcome = gm_srv.with_story_mut(|s| {
                    s.handle_party_action(&uuid_str, action, target_uuid.as_deref())
                });
                for (member_uuid, sync_pkt) in outcome.sync_packets {
                    if let Some(member) = self.find_player_by_uuid_str(&member_uuid) {
                        self.send_guildmark_channel(&member, CHANNEL_STORY, &sync_pkt.encode());
                    }
                }
                let _ = gm_srv.story_save();
            }
            StoryC2S::FactionAction {
                faction,
                advance_chapter,
            } => {
                if advance_chapter {
                    let outcome =
                        gm_srv.with_story_mut(|s| s.advance_faction_chapter(&uuid_str, faction));
                    if let StoryS2C::FactionStandingsSync {
                        sfx_cue: Some(ref cue),
                        ..
                    } = outcome.sync_packet
                    {
                        self.send_guildmark_cue(player, cue, 0.9);
                    }
                    self.send_guildmark_channel(
                        player,
                        CHANNEL_STORY,
                        &outcome.sync_packet.encode(),
                    );
                    let _ = gm_srv.story_save();
                } else {
                    let pkt = StoryS2C::FactionStandingsSync {
                        standings: gm_srv.with_story(|s| s.faction_standings_for(&uuid_str)),
                        sfx_cue: None,
                    };
                    self.send_guildmark_channel(player, CHANNEL_STORY, &pkt.encode());
                }
            }
            StoryC2S::InteractHollowThrone => {
                let throne_pos = [
                    pos.x.floor() as i32,
                    pos.y.floor() as i32,
                    pos.z.floor() as i32,
                ];
                let nearby: Vec<String> = self
                    .players
                    .load()
                    .iter()
                    .filter(|p| p.position().squared_distance_to_vec(&pos) <= 64.0 * 64.0)
                    .map(|p| p.gameprofile.id.to_string())
                    .collect();
                // Spawn Hollow King host entity only if all 7 shards are ready.
                let ready = gm_srv.with_story(|s| s.hollow_crown_progress().shards_found >= 7);
                if ready {
                    let spawn_vec = Vector3::new(pos.x + 6.0, pos.y, pos.z);
                    let ent = from_type(
                        boss_host_entity_type(BossKind::HollowKing),
                        spawn_vec,
                        self,
                        Uuid::new_v4(),
                    );
                    let entity_id = ent.get_entity().entity_id;
                    if let Ok((boss_out, story_pkt)) = gm_srv
                        .with_story_mut(|s| s.awaken_hollow_king(entity_id, throne_pos, &nearby))
                    {
                        ent.get_entity()
                            .set_custom_name(TextComponent::text(BossKind::HollowKing.default_title()));
                        ent.get_entity().set_custom_name_visible(true);
                        if let Some(living) = ent.get_living_entity() {
                            living.set_max_health(boss_out.scaled_max_hp);
                            living.set_health(boss_out.scaled_max_hp);
                        }
                        finalize_spawn(&ent, self, EntitySpawnReason::Command, None);
                        self.spawn_entity(ent);
                        self.guildmark_rpg
                            .boss_entity_to_encounter
                            .insert(entity_id, boss_out.encounter_id);
                        self.broadcast_guildmark_channel(
                            CHANNEL_STORY,
                            &boss_out.sync_packet.encode(),
                        );
                        self.broadcast_guildmark_channel(CHANNEL_STORY, &story_pkt.encode());
                        self.broadcast_guildmark_cue(SFX_BOSS_APPEAR, 1.0);
                        self.broadcast_guildmark_music(BossKind::HollowKing.music_key(1), 1.5);
                        let _ = gm_srv.story_save();
                    }
                } else {
                    let pkt = StoryS2C::HollowCrownSync {
                        progress: gm_srv.with_story(guildmark_server::d4_story::StoryAndBossEngine::hollow_crown_progress),
                        chapter_banner_title: None,
                        chapter_banner_subtitle: None,
                        sfx_cue: None,
                    };
                    self.send_guildmark_channel(player, CHANNEL_STORY, &pkt.encode());
                }
            }
            StoryC2S::RequestFullStorySync => {
                let nearest_cap = self
                    .with_guildmark_world(|gm_world| {
                        gm_world
                            .nearby_landmarks(pos.x.floor() as i32, pos.z.floor() as i32)
                            .nearest_capital
                    })
                    .flatten();
                self.send_story_full_sync(player, nearest_cap);
            }
        }
    }

    /// Dispatches incoming `guildmark:sea` (`SeaC2S`) packets (Multi-Crew Ships, Cooking, Seasons, Abyss).
    #[allow(clippy::too_many_lines)]
    pub fn handle_guildmark_sea_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = SeaC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();

        match msg {
            SeaC2S::ConstructShip {
                ship_class,
                name,
                dock_pos,
                yaw_deg,
            } => {
                let (ship_id, pkt, cue) = gm_srv.with_sea_mut(|sea| {
                    sea.construct_ship(&uuid_str, ship_class, &name, dock_pos, yaw_deg)
                });
                self.guildmark_rpg.track_ship(ship_id);
                self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                self.broadcast_guildmark_cue(cue, 0.9);
                let _ = gm_srv.sea_save();
            }
            SeaC2S::DockOrPackShip {
                ship_id,
                pack_to_item,
            } => {
                if let Ok((pkt, cue)) = gm_srv
                    .with_sea_mut(|sea| sea.dock_or_pack_ship(ship_id, &uuid_str, pack_to_item))
                {
                    if pack_to_item {
                        self.guildmark_rpg.untrack_ship(ship_id);
                    }
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                    self.broadcast_guildmark_cue(cue, 0.85);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::BoardShip {
                ship_id,
                preferred_seat,
            } => {
                if let Ok((_seat, _slot, boarded_pkt, sync_pkt)) = gm_srv.with_sea_mut(|sea| {
                    sea.board_ship(ship_id, &uuid_str, &player.gameprofile.name, preferred_seat)
                }) {
                    if let SeaS2C::CrewBoarded { ref member, .. } = boarded_pkt {
                        player.request_teleport(
                            Vector3::new(
                                member.world_pos[0],
                                member.world_pos[1],
                                member.world_pos[2],
                            ),
                            player.living_entity.entity.yaw.load(),
                            player.living_entity.entity.pitch.load(),
                        );
                    }
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &boarded_pkt.encode());
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &sync_pkt.encode());
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::ChangeSeat { ship_id, seat } => {
                if let Ok(sync_pkt) =
                    gm_srv.with_sea_mut(|sea| sea.change_seat(ship_id, &uuid_str, seat))
                {
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &sync_pkt.encode());
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::DisembarkShip { ship_id } => {
                if let Ok(disembark_pkt) =
                    gm_srv.with_sea_mut(|sea| sea.disembark_ship(ship_id, &uuid_str))
                {
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &disembark_pkt.encode());
                    if let Some(kin) = gm_srv.with_sea(|sea| sea.ship_kinematics(ship_id)) {
                        self.broadcast_guildmark_channel(
                            CHANNEL_SEA,
                            &SeaS2C::ShipSync(kin).encode(),
                        );
                    }
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::HelmControl(input) => {
                if let Ok(outcome) =
                    gm_srv.with_sea_mut(|sea| sea.apply_helm_control(&uuid_str, input))
                {
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &outcome.ship_sync.encode());
                    if let Some(cue) = outcome.sfx_cue {
                        self.broadcast_guildmark_cue(cue, 0.8);
                    }
                }
            }
            SeaC2S::RepairShip { ship_id, planks } => {
                if let Ok((pkt, cue)) = gm_srv.with_sea_mut(|sea| sea.repair_ship(ship_id, planks))
                {
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                    self.broadcast_guildmark_cue(cue, 0.85);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::HitchDraughtVehicle {
                vehicle_id,
                target_cart_id,
                hitch,
            } => {
                if let Ok((pkt, cue)) = gm_srv.with_sea_mut(|sea| {
                    sea.hitch_draught_vehicle(vehicle_id, target_cart_id, hitch)
                }) {
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                    self.broadcast_guildmark_cue(cue, 0.85);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::CookAtCampfire {
                station,
                campfire_pos: _,
                ingredients,
                timing_score,
                attention_score,
                care_score,
            } => {
                if let Ok((cook_pkt, cue)) = gm_srv.with_sea_mut(|sea| {
                    sea.cook_at_campfire(
                        &uuid_str,
                        station,
                        &ingredients,
                        1,
                        timing_score,
                        attention_score,
                        care_score,
                        true,
                    )
                }) {
                    self.send_guildmark_channel(player, CHANNEL_SEA, &cook_pkt.encode());
                    if let SeaS2C::CookingResult {
                        granted_buff: Some(buff),
                        ..
                    } = cook_pkt
                    {
                        let meal_pkt = SeaS2C::MealBuffSync {
                            active_buff: Some(buff),
                            winter_chilled: false,
                        };
                        self.send_guildmark_channel(player, CHANNEL_SEA, &meal_pkt.encode());
                    }
                    self.send_guildmark_cue(player, cue, 0.9);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::ConsumeDish {
                dish_kind,
                tier,
                stale,
            } => {
                if let Some((buff, cue)) =
                    gm_srv.with_sea_mut(|sea| sea.consume_dish(&uuid_str, dish_kind, tier, stale))
                {
                    let pkt = SeaS2C::MealBuffSync {
                        active_buff: Some(buff),
                        winter_chilled: false,
                    };
                    self.send_guildmark_channel(player, CHANNEL_SEA, &pkt.encode());
                    self.send_guildmark_cue(player, cue, 0.85);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::DelveAbyss { layer, lift_pos: _ } => {
                if let Ok((pkt, cue)) = gm_srv.with_sea_mut(|sea| sea.delve_abyss(&uuid_str, layer))
                {
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                    self.broadcast_guildmark_cue(cue, 0.9);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::AscendAbyss => {
                let (pkt, cue) = gm_srv.with_sea_mut(|sea| sea.ascend_abyss(&uuid_str));
                self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                self.broadcast_guildmark_cue(cue, 0.9);
                let _ = gm_srv.sea_save();
            }
            SeaC2S::BuildAbyssFob { layer, lift_pos: _ } => {
                let avail_marks = self.current_marks_for(&uuid_str);
                if let Ok((cost, pkt, cue)) =
                    gm_srv.with_sea_mut(|sea| sea.build_abyss_fob(&uuid_str, layer, avail_marks))
                {
                    self.apply_marks_delta(&uuid_str, -cost);
                    self.broadcast_guildmark_channel(CHANNEL_SEA, &pkt.encode());
                    self.broadcast_guildmark_cue(cue, 0.95);
                    let _ = gm_srv.sea_save();
                }
            }
            SeaC2S::RequestSync => {
                self.send_sea_full_sync(player);
            }
        }
    }

    /// Dispatches incoming `guildmark:empire` (`EmpireC2S`) packets and enforces live
    /// `punypumpkin:continental_lod` v3 synchronization + Wonder monument materialization.
    pub fn handle_guildmark_empire_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = EmpireC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let current_day = (self.get_world_age() / 24_000).max(1);

        let outcome = match gm_srv.empire_handle_c2s(&uuid_str, &player.gameprofile.name, &msg, current_day) {
            Ok(o) => o,
            Err(err) => {
                warn!("Guildmark empire_handle_c2s failed: {err}");
                return;
            }
        };

        // Sync personal Guild Marks wallet on successful treasury deposit/withdrawal.
        if outcome.ok
            && let EmpireC2S::TreasuryTransfer {
                deposit, amount, ..
            } = msg
        {
            let delta = if deposit { -amount } else { amount };
            self.apply_marks_delta(&uuid_str, delta);
        }

        self.apply_empire_outcome(Some(player), &outcome);
    }

    /// Applies an [`EmpireOutcome`]: materializes Wonder block mutations, commits 2PC rows,
    /// broadcasts `EmpireS2C` messages, and pushes live `punypumpkin:continental_lod` v3 whenever
    /// `world_era` or `built_wonders_mask` changed.
    pub fn apply_empire_outcome(self: &Arc<Self>, actor: Option<&Player>, outcome: &EmpireOutcome) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };

        // 1. Materialize Wonder monument stage blocks in loaded chunks & commit pending_block_mutations.
        if !outcome.block_mutations.is_empty() {
            for batch in &outcome.block_mutations {
                self.materialize_wonder_batch(batch);
            }
            if let Ok(pending) = gm_srv.pending_block_mutations() {
                for row in pending {
                    if row.kind == "wonder_stage_build" || row.kind == "wonder_complete" {
                        let _ = gm_srv.commit_block_mutation(row.tx_id);
                    }
                }
            }
        }

        // 2. Deliver / broadcast all EmpireS2C packets + SFX cues.
        let mut saw_era_update_pkt = false;
        for msg in &outcome.messages {
            if matches!(msg, EmpireS2C::EraAndWondersUpdated { .. }) {
                saw_era_update_pkt = true;
            }
            let bytes = msg.encode();
            match msg {
                EmpireS2C::OverviewSnapshot { .. } | EmpireS2C::ActionFeedback { .. } => {
                    if let Some(p) = actor {
                        self.send_guildmark_channel(p, CHANNEL_EMPIRE, &bytes);
                    } else {
                        self.broadcast_guildmark_channel(CHANNEL_EMPIRE, &bytes);
                    }
                }
                _ => {
                    self.broadcast_guildmark_channel(CHANNEL_EMPIRE, &bytes);
                }
            }
            if let Some(cue) = extract_empire_sfx(msg) {
                self.broadcast_guildmark_cue(cue, 0.95);
            }
        }

        // 3. Live 256-chunk horizon refresh whenever world_era or built_wonders_mask changed!
        let cur_era = gm_srv.world_era();
        let cur_mask = gm_srv.built_wonders_mask();
        let prev_era = self.guildmark_rpg.last_lod_era.load(Ordering::Relaxed);
        let prev_mask = self
            .guildmark_rpg
            .last_lod_wonders_mask
            .load(Ordering::Relaxed);
        if outcome.lod_sync.is_some() || cur_era != prev_era || cur_mask != prev_mask {
            self.broadcast_live_continental_lod();
            if !saw_era_update_pkt {
                let sync_pkt = EmpireS2C::EraAndWondersUpdated {
                    world_era: cur_era,
                    built_wonders_mask: cur_mask,
                    reason: "World Era / Wonder Horizon updated".to_owned(),
                };
                self.broadcast_guildmark_channel(CHANNEL_EMPIRE, &sync_pkt.encode());
            }
        }
    }

    // ── Combat & Death Cross-Hooks (D2 Contract Kills + D3 Sieges + D4 Field Bosses) ─────────────

    /// Routes player damage against an active Guildmark Field Boss / Lair Boss encounter.
    /// Returns `true` if `target_entity_id` is a tracked Guildmark Boss.
    pub fn guildmark_route_boss_damage(
        &self,
        attacker: &Player,
        target_entity_id: i32,
        hp_damage: f32,
        posture_damage: f32,
    ) -> bool {
        let Some(ref gm_srv) = self.guildmark_server else {
            return false;
        };
        let Some(enc_ref) = self
            .guildmark_rpg
            .boss_entity_to_encounter
            .get(&target_entity_id)
        else {
            return false;
        };
        let encounter_id = *enc_ref;
        drop(enc_ref);

        let apos = attacker.position();
        let attacker_uuid = attacker.gameprofile.id.to_string();
        let nearby_coop: Vec<String> = self
            .players
            .load()
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(&apos) <= 64.0 * 64.0)
            .map(|p| p.gameprofile.id.to_string())
            .collect();

        let Some(outcome) = gm_srv.with_story_mut(|s| {
            s.apply_boss_damage(
                encounter_id,
                &attacker_uuid,
                hp_damage,
                posture_damage,
                &nearby_coop,
            )
        }) else {
            return false;
        };

        self.broadcast_guildmark_channel(CHANNEL_STORY, &outcome.boss_sync.encode());
        if let StoryS2C::BossEncounterSync {
            ref boss,
            sfx_cue: Some(ref cue),
            ..
        } = outcome.boss_sync
        {
            self.broadcast_guildmark_cue(cue, 1.0);
            if outcome.phase_shifted
                && let Some(music) = boss.kind.music_key(boss.phase)
            {
                self.broadcast_guildmark_music(Some(music), 1.0);
            }
        }

        if outcome.slain {
            self.guildmark_rpg
                .boss_entity_to_encounter
                .remove(&target_entity_id);
            if let Some(ent) = self.get_entity_by_id(target_entity_id)
                && let Some(living) = ent.get_living_entity()
                && !living.dead.load(Ordering::Relaxed)
            {
                living.set_health(0.0);
            }
            if let Some(ref vanq) = outcome.vanquished_packet {
                self.broadcast_guildmark_channel(CHANNEL_STORY, &vanq.encode());
                self.broadcast_guildmark_cue(SFX_FOE_VANQUISHED, 1.0);
            }
            self.broadcast_guildmark_music(None, 2.0);
            let current_day = (self.get_world_age() / 24_000).max(1);
            // Independent instanced boss loot delivered privately to each participant!
            for (recipient_uuid, _drop, drop_pkt) in outcome.instanced_drops {
                if let Some(member) = self.find_player_by_uuid_str(&recipient_uuid) {
                    self.send_guildmark_channel(&member, CHANNEL_STORY, &drop_pkt.encode());
                }
                if let Some(comp_pkt) = gm_srv.with_story_mut(|s| {
                    s.record_companion_deed(&recipient_uuid, CompanionDeed::Boss, current_day)
                }) && let Some(member) = self.find_player_by_uuid_str(&recipient_uuid)
                {
                    self.send_guildmark_channel(&member, CHANNEL_STORY, &comp_pkt.encode());
                }
            }
            if let Some(ref lair_pkt) = outcome.lair_sync {
                self.broadcast_guildmark_channel(CHANNEL_STORY, &lair_pkt.encode());
            }
            if let Some(ref story_pkt) = outcome.story_sync {
                self.broadcast_guildmark_channel(CHANNEL_STORY, &story_pkt.encode());
            }
            if let Err(err) = gm_srv.story_save() {
                warn!("Guildmark story_save failed after boss defeat: {err}");
            }
        }
        true
    }

    /// Hooks hostile mob death from `guildmark_on_living_death` to advance Slice D2 Co-Op
    /// Contracts (within 128 blocks), D3 Village Sieges, and finish any slain D4 Boss encounter.
    pub fn guildmark_rpg_on_hostile_death(
        &self,
        dead_entity: &dyn EntityBase,
        killer_player: &Player,
    ) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let dead_eid = dead_entity.get_entity().entity_id;

        // If this entity was an active Guildmark Field Boss killed via vanilla damage, resolve cleanly!
        if self.guildmark_rpg.boss_entity_to_encounter.contains_key(&dead_eid) {
            let _ = self.guildmark_route_boss_damage(killer_player, dead_eid, 1_000_000.0, 0.0);
        }

        // D2: Shared 128-block Co-Op Contract kill credit for all online participants!
        let kpos = killer_player.position();
        let killer_uuid = killer_player.gameprofile.id.to_string();
        let target_key = format!("minecraft:{}", dead_entity.get_entity().entity_type.resource_name);
        let online = self.players.load();
        let owned_locs: Vec<(String, [f64; 3])> = online
            .iter()
            .map(|p| {
                let pp = p.position();
                (p.gameprofile.id.to_string(), [pp.x, pp.y, pp.z])
            })
            .collect();
        let locs: Vec<PlayerLocation<'_>> = owned_locs
            .iter()
            .map(|(u, p)| PlayerLocation {
                uuid: u.as_str(),
                pos: *p,
            })
            .collect();

        let quest_events = gm_srv.with_contracts_mut(|c| {
            c.record_kill_or_objective(
                &killer_uuid,
                [kpos.x, kpos.y, kpos.z],
                &target_key,
                None,
                &locs,
                1,
            )
        });
        for (recipient_uuid, pkt) in quest_events {
            if let Some(target) = self.find_player_by_uuid_str(&recipient_uuid) {
                if let QuestS2C::ContractUpdated {
                    sfx_cue: Some(ref cue),
                    ..
                } = pkt
                {
                    self.send_guildmark_cue(&target, cue, 0.85);
                }
                self.send_guildmark_channel(&target, CHANNEL_QUEST, &pkt.encode());
            }
        }

        // D3: Credit nearby village siege defense if a siege is active near the kill!
        let world_tick = self.get_world_age() as u64;
        if let Some(vid) = self.nearest_village_id(kpos.x.floor() as i32, kpos.z.floor() as i32)
            && let Some(siege_pkt) =
                gm_srv.with_living_world_mut(|lw| lw.report_siege_combat(vid, 1, 0, world_tick))
        {
            self.broadcast_guildmark_channel(CHANNEL_SETTLEMENT, &siege_pkt.encode());
        }
    }

    /// Fallback when a tracked Guildmark Field Boss dies from non-player causes (`/kill`, fall, lava).
    pub fn guildmark_rpg_on_non_player_boss_death(&self, dead_entity: &dyn EntityBase) {
        let dead_eid = dead_entity.get_entity().entity_id;
        if !self
            .guildmark_rpg
            .boss_entity_to_encounter
            .contains_key(&dead_eid)
        {
            return;
        }
        let dpos = dead_entity.get_entity().pos.load();
        let nearest = self
            .players
            .load()
            .iter()
            .min_by(|a, b| {
                a.position()
                    .squared_distance_to_vec(&dpos)
                    .total_cmp(&b.position().squared_distance_to_vec(&dpos))
            })
            .cloned();
        if let Some(finisher) = nearest {
            let _ = self.guildmark_route_boss_damage(&finisher, dead_eid, 1_000_000.0, 0.0);
        } else {
            self.guildmark_rpg
                .boss_entity_to_encounter
                .remove(&dead_eid);
        }
    }

    // ── Deterministic World Materialization (D3 Villages, D4 Capitals, D4 Bosses, D6 Wonders) ────

    /// Idempotently materializes a D3 village's bell plaza, Quest Board, Coach Post, Market Stall,
    /// and voiced Townsfolk NPCs inside currently loaded chunks.
    #[allow(clippy::too_many_lines)]
    pub fn materialize_village_in_world(
        self: &Arc<Self>,
        desc: &VillageMaterializationDescriptor,
    ) -> bool {
        {
            let mut guard = self
                .guildmark_rpg
                .materialized_villages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.insert(desc.village_id) {
                return false;
            }
        }

        let [cx, cy_hint, cz] = desc.center;
        if self.is_chunk_loaded_for_block(cx, cz) {
            let cy = self.safe_surface_y_if_loaded(cx, cz, cy_hint);
            // Cobblestone bell-square plaza (5x5) + central Guild Bell pillar.
            for dx in -2..=2 {
                for dz in -2..=2 {
                    let bx = cx + dx;
                    let bz = cz + dz;
                    if self.is_chunk_loaded_for_block(bx, bz) {
                        self.set_block_state(
                            &BlockPos::new(bx, cy, bz),
                            Block::COBBLESTONE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                        for dy in 1..=3 {
                            self.set_block_state(
                                &BlockPos::new(bx, cy + dy, bz),
                                Block::AIR.default_state.id,
                                BlockFlags::NOTIFY_ALL,
                            );
                        }
                    }
                }
            }
            self.set_block_state(
                &BlockPos::new(cx, cy + 1, cz),
                Block::OAK_FENCE.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            self.set_block_state(
                &BlockPos::new(cx, cy + 2, cz),
                Block::BELL.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );

            // Key civic landmarks (Quest Board lectern, Market Stall, Coach Post lantern).
            for b in &desc.buildings {
                let [ox, oy_hint, oz] = b.origin;
                if !self.is_chunk_loaded_for_block(ox, oz) {
                    continue;
                }
                let oy = self.safe_surface_y_if_loaded(ox, oz, oy_hint);
                match b.kind {
                    BuildingKind::QuestBoard => {
                        self.set_block_state(
                            &BlockPos::new(ox, oy + 1, oz),
                            Block::LECTERN.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    BuildingKind::CoachPost => {
                        self.set_block_state(
                            &BlockPos::new(ox, oy + 1, oz),
                            Block::SPRUCE_FENCE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                        self.set_block_state(
                            &BlockPos::new(ox, oy + 2, oz),
                            Block::LANTERN.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    BuildingKind::MarketStall => {
                        self.set_block_state(
                            &BlockPos::new(ox, oy + 1, oz),
                            Block::BARREL.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    _ => {}
                }
            }

            // Spawn voiced Townsfolk Villager NPCs around the village square (up to 6 per village).
            for npc in desc.townsfolk.iter().take(6) {
                let [sx, sy_hint, sz] = npc.spawn_pos;
                if !self.is_chunk_loaded_for_block(sx, sz) {
                    continue;
                }
                let sy = self.safe_surface_y_if_loaded(sx, sz, sy_hint);
                let spawn_pos = Vector3::new(f64::from(sx) + 0.5, f64::from(sy + 1), f64::from(sz) + 0.5);
                let ent = from_type(&EntityType::VILLAGER, spawn_pos, self, Uuid::new_v4());
                let label = format!("{} ({})", npc.name, npc.role.display_name());
                ent.get_entity().set_custom_name(TextComponent::text(label));
                ent.get_entity().set_custom_name_visible(true);
                let world_eid = ent.get_entity().entity_id;
                finalize_spawn(&ent, self, EntitySpawnReason::Structure, None);
                self.spawn_entity(ent);
                self.guildmark_rpg
                    .spawned_townsfolk_map
                    .insert(world_eid, (desc.village_id, npc.entity_id));
            }
        }

        info!(
            "Guildmark: Materialized village #{} '{}' at ({}, {}, {}) ({} townsfolk)",
            desc.village_id,
            desc.name,
            desc.center[0],
            desc.center[1],
            desc.center[2],
            desc.townsfolk.len()
        );
        true
    }

    /// Idempotently materializes deterministic Walled Capital masonry (gatehouse arches, bastion
    /// watchtower plinths, and Grand Plaza paving) in currently loaded chunks.
    pub fn materialize_capital_in_world(self: &Arc<Self>, layout: &GeneratedCapitalLayout) -> bool {
        {
            let mut guard = self
                .guildmark_rpg
                .materialized_capitals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.insert(layout.capital_id) {
                return false;
            }
        }

        // Materialize Grand Plaza heraldic center dais if loaded.
        if self.is_chunk_loaded_for_block(layout.center_x, layout.center_z) {
            let cy = self.safe_surface_y_if_loaded(layout.center_x, layout.center_z, layout.base_y);
            for dx in -4..=4 {
                for dz in -4..=4 {
                    let bx = layout.center_x + dx;
                    let bz = layout.center_z + dz;
                    if self.is_chunk_loaded_for_block(bx, bz) {
                        let mat = if dx.abs() == 4 || dz.abs() == 4 {
                            Block::POLISHED_DEEPSLATE.default_state.id
                        } else if dx == 0 && dz == 0 {
                            Block::GILDED_BLACKSTONE.default_state.id
                        } else {
                            Block::STONE_BRICKS.default_state.id
                        };
                        self.set_block_state(&BlockPos::new(bx, cy, bz), mat, BlockFlags::NOTIFY_ALL);
                    }
                }
            }
            // Central Citadel beacon pillar.
            for dy in 1..=5 {
                self.set_block_state(
                    &BlockPos::new(layout.center_x, cy + dy, layout.center_z),
                    Block::CHISELED_STONE_BRICKS.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
            }
            self.set_block_state(
                &BlockPos::new(layout.center_x, cy + 6, layout.center_z),
                Block::SEA_LANTERN.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
        }

        // Materialize arched masonry gatehouses where chunks are loaded.
        for gate in &layout.gatehouses {
            if !self.is_chunk_loaded_for_block(gate.x, gate.z) {
                continue;
            }
            let gy = self.safe_surface_y_if_loaded(gate.x, gate.z, gate.y);
            for side_off in [-3, 3] {
                for dy in 0..=8 {
                    let px = gate.x + side_off;
                    let pz = gate.z;
                    if self.is_chunk_loaded_for_block(px, pz) {
                        self.set_block_state(
                            &BlockPos::new(px, gy + dy, pz),
                            Block::STONE_BRICKS.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                }
            }
            for arch_x in -3..=3 {
                let px = gate.x + arch_x;
                if self.is_chunk_loaded_for_block(px, gate.z) {
                    self.set_block_state(
                        &BlockPos::new(px, gy + 8, gate.z),
                        Block::POLISHED_DEEPSLATE.default_state.id,
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            }
        }

        info!(
            "Guildmark: Materialized Walled Capital '{}' (id={}) at ({}, {}, {})",
            layout.name, layout.capital_id, layout.center_x, layout.base_y, layout.center_z
        );
        true
    }

    /// Spawns a live Guildmark Field Boss / Lair Boss / Hollow King entity with Co-Op scaled HP,
    /// registers it in `StoryAndBossEngine`, and broadcasts the HUD Boss Bar + intro audio.
    pub fn spawn_guildmark_boss(
        self: &Arc<Self>,
        kind: BossKind,
        pos: Vector3<f64>,
        tier: u8,
        custom_name: Option<String>,
        linked_lair_id: Option<i64>,
        linked_courtier: Option<CourtierKind>,
    ) -> Option<(i64, i32, f32)> {
        let gm_srv = self.guildmark_server.as_ref()?;
        let nearby: Vec<String> = self
            .players
            .load()
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(&pos) <= 64.0 * 64.0)
            .map(|p| p.gameprofile.id.to_string())
            .collect();

        let ent = from_type(boss_host_entity_type(kind), pos, self, Uuid::new_v4());
        let entity_id = ent.get_entity().entity_id;
        let display = custom_name
            .clone()
            .unwrap_or_else(|| kind.default_title().to_owned());
        let anchor = [
            pos.x.floor() as i32,
            pos.y.floor() as i32,
            pos.z.floor() as i32,
        ];

        let outcome = gm_srv.with_story_mut(|s| {
            s.spawn_boss_encounter(
                kind,
                custom_name,
                entity_id,
                anchor,
                tier.max(1),
                &nearby,
                linked_lair_id,
                linked_courtier,
            )
        });

        ent.get_entity().set_custom_name(TextComponent::text(display));
        ent.get_entity().set_custom_name_visible(true);
        if let Some(living) = ent.get_living_entity() {
            living.set_max_health(outcome.scaled_max_hp);
            living.set_health(outcome.scaled_max_hp);
        }
        finalize_spawn(&ent, self, EntitySpawnReason::Command, None);
        self.spawn_entity(ent);

        self.guildmark_rpg
            .boss_entity_to_encounter
            .insert(entity_id, outcome.encounter_id);
        self.broadcast_guildmark_channel(CHANNEL_STORY, &outcome.sync_packet.encode());
        self.broadcast_guildmark_cue(kind.intro_sfx(), 1.0);
        if let Some(music) = kind.music_key(1) {
            self.broadcast_guildmark_music(Some(music), 1.5);
        }
        let _ = gm_srv.story_save();
        Some((outcome.encounter_id, entity_id, outcome.scaled_max_hp))
    }

    /// Materializes a compact, majestic vertical tier of an Era V World-Wonder monument in loaded chunks.
    pub fn materialize_wonder_batch(self: &Arc<Self>, batch: &WonderBlockMutationBatch) {
        let [ax, ay_hint, az] = batch.anchor_pos;
        if !self.is_chunk_loaded_for_block(ax, az) {
            return;
        }
        let base_y = self.safe_surface_y_if_loaded(ax, az, ay_hint);
        let radius = batch.radius.min(6);
        let top_offset = match batch.stage {
            WonderStage::Foundation => 2,
            WonderStage::Masonry => 8,
            WonderStage::Framing => 14,
            WonderStage::Spire => 20,
            WonderStage::Completed => 26,
        };
        let block_id = match batch.stage {
            WonderStage::Foundation => Block::POLISHED_DEEPSLATE.default_state.id,
            WonderStage::Masonry => Block::STONE_BRICKS.default_state.id,
            WonderStage::Framing => Block::GILDED_BLACKSTONE.default_state.id,
            WonderStage::Spire => Block::GOLD_BLOCK.default_state.id,
            WonderStage::Completed => Block::SEA_LANTERN.default_state.id,
        };

        // Plinth base footprint.
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx * dx + dz * dz <= radius * radius {
                    let bx = ax + dx;
                    let bz = az + dz;
                    if self.is_chunk_loaded_for_block(bx, bz) {
                        self.set_block_state(
                            &BlockPos::new(bx, base_y, bz),
                            Block::POLISHED_DEEPSLATE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                }
            }
        }
        // Tapered monument column & luminous sovereign crown.
        let max_world_y = self.dimension.min_y + self.dimension.height - 2;
        for dy in 1..=top_offset {
            let y = (base_y + dy).min(max_world_y);
            let ring_r = i32::from(dy <= top_offset - 3);
            for dx in -ring_r..=ring_r {
                for dz in -ring_r..=ring_r {
                    let bx = ax + dx;
                    let bz = az + dz;
                    if self.is_chunk_loaded_for_block(bx, bz) {
                        let state = if dy == top_offset {
                            Block::SEA_LANTERN.default_state.id
                        } else if dy >= top_offset - 3 {
                            Block::GOLD_BLOCK.default_state.id
                        } else {
                            block_id
                        };
                        self.set_block_state(&BlockPos::new(bx, y, bz), state, BlockFlags::NOTIFY_ALL);
                    }
                }
            }
        }
        info!(
            "Guildmark: Materialized World-Wonder #{} ({:?}, stage={:?}) at ({}, {}, {})",
            batch.wonder_id, batch.wonder_kind, batch.stage, ax, base_y, az
        );
    }

    // ── Thin Real-API Helpers for `/guildmark` Operator Command ──────────────────────────────────

    /// Ensures a village near `pos`, materializes it in-world, and broadcasts `VillageOverview`.
    pub fn guildmark_cmd_materialize_village(self: &Arc<Self>, pos: Vector3<f64>) -> Option<String> {
        let gm_srv = self.guildmark_server.as_ref()?;
        let bx = pos.x.floor() as i32;
        let by = pos.y.floor() as i32;
        let bz = pos.z.floor() as i32;
        let seed = self.level.guildmark_snapshot.seed;

        let (desc, overview) = gm_srv.with_living_world_mut(|lw| {
            // Find existing village within 160 blocks or add a fresh living village right nearby.
            let mut chosen = None;
            let count = lw.village_count() as i64;
            for vid in 1..=count.saturating_add(32) {
                if let Some(s) = lw.village_summary(vid) {
                    let dx = s.x - bx;
                    let dz = s.z - bz;
                    if dx * dx + dz * dz <= 160 * 160 {
                        chosen = Some(vid);
                        break;
                    }
                }
            }
            let vid = chosen.unwrap_or_else(|| {
                let id = lw.add_village(None, bx + 10, by, bz + 10, 32, 2, 16, 1, 0);
                if id != 1 && lw.village_summary(1).is_some() {
                    let _ = lw.connect_villages_by_road(id, 1, true, 0.04);
                }
                id
            });
            lw.populate_default_townsfolk(vid, seed);
            let desc = lw.materialize_village(vid)?;
            let overview = lw.build_village_overview(vid)?;
            Some((desc, overview))
        })?;

        let newly_built = self.materialize_village_in_world(&desc);
        self.broadcast_guildmark_channel(CHANNEL_SETTLEMENT, &overview.encode());
        let _ = gm_srv.living_world_save();
        Some(format!(
            "Village #{} '{}' ready at ({}, {}, {}) with {} townsfolk (newly_materialized={newly_built})",
            desc.village_id,
            desc.name,
            desc.center[0],
            desc.center[1],
            desc.center[2],
            desc.townsfolk.len()
        ))
    }

    /// Locates/ensures a 64×64 Walled Capital, materializes its landmarks, and broadcasts `CapitalLayoutSync`.
    pub fn guildmark_cmd_materialize_capital(self: &Arc<Self>, pos: Vector3<f64>) -> Option<String> {
        let gm_srv = self.guildmark_server.as_ref()?;
        let bx = pos.x.floor() as i32;
        let by = pos.y.floor() as i32;
        let bz = pos.z.floor() as i32;

        let cap_site = self
            .with_guildmark_world(|gm_world| gm_world.nearby_landmarks(bx, bz).nearest_capital)
            .flatten()
            .unwrap_or(CapitalSite {
                macro_x: block_to_macro(bx),
                macro_z: block_to_macro(bz),
                x: bx + 20,
                z: bz + 20,
                base_y: by,
                keep_y: by + 12,
                harbour: None,
            });
        let layout = gm_srv.with_story_mut(|s| {
            let cap = s.ensure_capital_for_site(cap_site).clone();
            let _ = s.discover_capital_district(cap.capital_id, CapitalDistrictKind::GrandPlaza);
            cap
        });
        let newly_built = self.materialize_capital_in_world(&layout);
        let pkt = StoryS2C::CapitalLayoutSync {
            layout: layout.to_wire_summary(),
        };
        self.broadcast_guildmark_channel(CHANNEL_STORY, &pkt.encode());
        let _ = gm_srv.story_save();
        Some(format!(
            "Walled Capital '{}' (id={}) at ({}, {}, {}), {} gates, {} districts (newly_materialized={newly_built})",
            layout.name,
            layout.capital_id,
            layout.center_x,
            layout.base_y,
            layout.center_z,
            layout.gatehouses.len(),
            layout.districts.len()
        ))
    }

    /// Right-click block hook for Slice D5 Campfire cooking: right-clicking a regular
    /// `Block::CAMPFIRE` (never `SOUL_CAMPFIRE` Wardfire) cooks a hearty meal batch, grants
    /// the active meal buff, broadcasts `SeaS2C::CookingResult` + `MealBuffSync` + SFX, and persists.
    pub fn try_cook_guildmark_campfire(&self, player: &Player, pos: &BlockPos) -> bool {
        let Some(ref gm_srv) = self.guildmark_server else {
            return false;
        };
        if self.get_block(pos) != &Block::CAMPFIRE {
            return false;
        }
        let uuid_str = player.gameprofile.id.to_string();
        let ingredients = vec![
            ("minecraft:beef".to_owned(), 3),
            ("minecraft:carrot".to_owned(), 2),
            ("minecraft:potato".to_owned(), 1),
            ("minecraft:wheat".to_owned(), 1),
            ("minecraft:brown_mushroom".to_owned(), 1),
        ];
        match gm_srv.with_sea_mut(|sea| {
            sea.cook_at_campfire(
                &uuid_str,
                CookStation::Campfire,
                &ingredients,
                1,
                0.92,
                0.90,
                0.90,
                true,
            )
        }) {
            Ok((cook_pkt, cue)) => {
                self.send_guildmark_channel(player, CHANNEL_SEA, &cook_pkt.encode());
                if let SeaS2C::CookingResult {
                    granted_buff: Some(buff),
                    ref dish_name,
                    ..
                } = cook_pkt
                {
                    let meal_pkt = SeaS2C::MealBuffSync {
                        active_buff: Some(buff),
                        winter_chilled: false,
                    };
                    self.send_guildmark_channel(player, CHANNEL_SEA, &meal_pkt.encode());
                    info!(
                        "Guildmark: Campfire cooked '{dish_name}' for {} at ({}, {}, {})",
                        player.gameprofile.name, pos.0.x, pos.0.y, pos.0.z
                    );
                }
                self.send_guildmark_cue(player, cue, 0.9);
                let _ = gm_srv.sea_save();
                true
            }
            Err(err) => {
                warn!("Guildmark campfire cook failed for {}: {err}", player.gameprofile.name);
                false
            }
        }
    }

    /// Selects the next unslain Hollow Crown Courtier (`Broodmother` -> `AshWarden`) so defeating
    /// a spawned Field Boss advances world-scoped Hollow Crown shards & shared story flags.
    #[must_use]
    pub fn guildmark_next_unslain_courtier(&self) -> Option<CourtierKind> {
        let gm_srv = self.guildmark_server.as_ref()?;
        gm_srv.with_story(|s| {
            CourtierKind::ALL
                .into_iter()
                .find(|c| s.story_flag(&format!("hollow_crown.courtier.{}", c.id_str())).is_none())
        })
    }

    /// Launches a Caravel ship via `SeaAndSeasonEngine::construct_ship` and optionally boards caller.
    pub fn guildmark_cmd_launch_ship(
        &self,
        owner_uuid: &str,
        owner_name: &str,
        pos: Vector3<f64>,
        yaw_deg: f32,
        board_player: Option<&Player>,
    ) -> Option<String> {
        let gm_srv = self.guildmark_server.as_ref()?;
        let dock_pos = [pos.x, self.sample_sea_water(pos.x, pos.z).surface_y, pos.z];
        let (ship_id, sync_pkt, cue) = gm_srv.with_sea_mut(|sea| {
            sea.construct_ship(owner_uuid, ShipClass::Caravel, "Dawnbreaker", dock_pos, yaw_deg)
        });
        self.guildmark_rpg.track_ship(ship_id);
        self.broadcast_guildmark_channel(CHANNEL_SEA, &sync_pkt.encode());
        self.broadcast_guildmark_cue(cue, 0.9);
        info!(
            "Guildmark: Launched ship_id={ship_id} pos=({:.1}, {:.1}, {:.1}) yaw={yaw_deg:.1}",
            dock_pos[0], dock_pos[1], dock_pos[2]
        );

        if let Some(p) = board_player
            && let Ok((_seat, _slot, boarded_pkt, after_sync)) = gm_srv.with_sea_mut(|sea| {
                sea.board_ship(ship_id, owner_uuid, owner_name, Some(CrewSeat::Helm))
            })
        {
            if let SeaS2C::CrewBoarded { ref member, .. } = boarded_pkt {
                p.request_teleport(
                    Vector3::new(member.world_pos[0], member.world_pos[1], member.world_pos[2]),
                    yaw_deg,
                    0.0,
                );
            }
            self.broadcast_guildmark_channel(CHANNEL_SEA, &boarded_pkt.encode());
            self.broadcast_guildmark_channel(CHANNEL_SEA, &after_sync.encode());
        }
        let _ = gm_srv.sea_save();
        Some(format!(
            "Launched Caravel 'Dawnbreaker' (ship_id={ship_id}) at ({:.1}, {:.1}, {:.1})",
            dock_pos[0], dock_pos[1], dock_pos[2]
        ))
    }

    /// Drives the real `GuildmarkServer::empire_handle_c2s` pipeline to ascend a Realm to Era V,
    /// commission & complete a Sovereign Beacon Spire World-Wonder, persist `pending_block_mutations`,
    /// materialize the monument, and immediately broadcast live `punypumpkin:continental_lod` v3!
    #[allow(clippy::too_many_lines)]
    pub fn guildmark_cmd_complete_wonder(
        self: &Arc<Self>,
        actor: Option<&Player>,
        actor_uuid: &str,
        actor_name: &str,
        pos: Vector3<f64>,
    ) -> Option<String> {
        let gm_srv = self.guildmark_server.as_ref()?;
        // Align 1-to-1 with the surveyed GuildmarkWorld Era V Wonder plinth so the voxel monument
        // and PunyHorizon's 256-chunk far-LOD spire sit at the exact same world coordinates & bit!
        let surveyed_wonder = self
            .with_guildmark_world(|gm_world| gm_world.nearby_landmarks(0, 0).nearest_wonder)
            .flatten();
        let anchor = surveyed_wonder.map_or_else(
            || {
                [
                    pos.x.floor() as i32 + 12,
                    pos.y.floor() as i32,
                    pos.z.floor() as i32 + 12,
                ]
            },
            |w| [w.x, w.base_y, w.z],
        );
        let mut day = (self.get_world_age() / 24_000).max(1);

        // 1. Ensure a Realm exists.
        let existing_realm_id = match gm_srv.empire_overview_snapshot(None) {
            EmpireS2C::OverviewSnapshot {
                realm: Some(r), ..
            } => Some(r.realm_id),
            _ => None,
        };
        let realm_id = if let Some(rid) = existing_realm_id {
            rid
        } else {
            let found = gm_srv
                .empire_handle_c2s(
                    actor_uuid,
                    actor_name,
                    &EmpireC2S::FoundRealm {
                        name: "Highcrown".to_owned(),
                        path: CharterPath::Martial,
                        capital_pos: anchor,
                    },
                    day,
                )
                .ok()?;
            self.apply_empire_outcome(actor, &found);
            1
        };

        // 2. Fund treasury, annex 3 vassals, elevate city tier, advance prosperity & Era I -> V.
        let _ = gm_srv.empire_handle_c2s(
            actor_uuid,
            actor_name,
            &EmpireC2S::TreasuryTransfer {
                realm_id,
                deposit: true,
                amount: 60_000,
            },
            day,
        );
        for (idx, vname) in ["Oakhaven", "Redmill", "Stoneford"].iter().enumerate() {
            let _ = gm_srv.empire_handle_c2s(
                actor_uuid,
                actor_name,
                &EmpireC2S::AnnexVassal {
                    realm_id,
                    settlement_name: (*vname).to_owned(),
                    fealty: FealtyTier::Vassal,
                    pos: [anchor[0] + (idx as i32 + 1) * 160, anchor[1], anchor[2]],
                },
                day,
            );
        }
        for _ in 0..4 {
            let _ = gm_srv.empire_handle_c2s(
                actor_uuid,
                actor_name,
                &EmpireC2S::ElevateCityTier { realm_id },
                day,
            );
        }
        for _ in 0..60 {
            day += 1;
            let _ = gm_srv.empire_tick_day(day);
        }
        for _ in 0..4 {
            if let Ok(era_out) = gm_srv.empire_handle_c2s(
                actor_uuid,
                actor_name,
                &EmpireC2S::AdvanceEra { realm_id },
                day,
            ) {
                self.apply_empire_outcome(actor, &era_out);
            }
        }

        // 3. Pick the surveyed site's wonder_bit (when unbuilt) or first unbuilt bit (0..64),
        //    commission, and contribute to Completed!
        let cur_mask = gm_srv.built_wonders_mask();
        let preferred_bit = surveyed_wonder.map(|w| w.wonder_id & 63);
        let wonder_bit = preferred_bit
            .filter(|&b| (cur_mask & (1u64 << b)) == 0)
            .or_else(|| (0u8..64u8).find(|&b| (cur_mask & (1u64 << b)) == 0))
            .unwrap_or(0);
        let comm = gm_srv
            .empire_handle_c2s(
                actor_uuid,
                actor_name,
                &EmpireC2S::CommissionWonder {
                    realm_id,
                    kind: WonderKind::SovereignBeaconSpire,
                    name: format!("Spire of Dawn #{wonder_bit}"),
                    wonder_bit,
                    anchor_pos: anchor,
                },
                day,
            )
            .ok()?;
        let wonder_id = comm
            .messages
            .iter()
            .find_map(|m| match m {
                EmpireS2C::WonderProgressUpdated { wonder, .. } => Some(wonder.wonder_id),
                _ => None,
            })
            .unwrap_or(1);
        self.apply_empire_outcome(actor, &comm);

        let completed = gm_srv
            .empire_handle_c2s(
                actor_uuid,
                actor_name,
                &EmpireC2S::ContributeWonder {
                    wonder_id,
                    materials: 100_000,
                    marks: 0,
                },
                day,
            )
            .ok()?;
        self.apply_empire_outcome(actor, &completed);

        let final_era = gm_srv.world_era();
        let final_mask = gm_srv.built_wonders_mask();
        info!(
            "Guildmark: Completed Era V World-Wonder #{wonder_id} at ({}, {}, {}) wonder_bit={wonder_bit} era={final_era} built_wonders_mask=0x{final_mask:016x}",
            anchor[0], anchor[1], anchor[2]
        );
        Some(format!(
            "Completed Era V World-Wonder #{wonder_id} (bit={wonder_bit}) at ({}, {}, {}) -> live continental_lod v3 era={final_era}, mask=0x{final_mask:016x}",
            anchor[0], anchor[1], anchor[2]
        ))
    }

    /// Formats a concise multi-slice status summary for `/guildmark status`.
    pub fn guildmark_cmd_status(&self, player: Option<&Player>) -> String {
        let Some(ref gm_srv) = self.guildmark_server else {
            return "Guildmark server runtime is not active in this dimension.".to_owned();
        };
        let era = gm_srv.world_era();
        let mask = gm_srv.built_wonders_mask();
        let villages = gm_srv.with_living_world(guildmark_server::d3_world::LivingWorldEngine::village_count);
        let caravans = gm_srv.with_living_world(guildmark_server::d3_world::LivingWorldEngine::caravan_count);
        let roads = gm_srv.with_living_world(guildmark_server::d3_world::LivingWorldEngine::road_count);
        let regions = gm_srv.with_contracts(guildmark_server::d2_contracts::ContractAndAtlasEngine::discovered_region_count);
        let fog_tiles = gm_srv.with_contracts(guildmark_server::d2_contracts::ContractAndAtlasEngine::fog_tile_count);
        let season = gm_srv.with_sea(guildmark_server::d5_sea::SeaAndSeasonEngine::season_snapshot);
        let ships = self.guildmark_rpg.ship_ids_snapshot().len();
        let active_bosses = self.guildmark_rpg.boss_entity_to_encounter.len();
        let hc = gm_srv.with_story(guildmark_server::d4_story::StoryAndBossEngine::hollow_crown_progress);
        let player_line = player.map_or_else(String::new, |p| {
            let uid = p.gameprofile.id.to_string();
            let rank = gm_srv.with_contracts(|c| c.rank_of(&uid));
            let marks = self.current_marks_for(&uid);
            format!(
                " | Player {}: Rank {} Lv.{} ({} XP, {} Marks)",
                p.gameprofile.name,
                rank.rank.letter(),
                rank.level,
                rank.xp,
                marks
            )
        });
        format!(
            "Guildmark Fusion [Era {era}, Wonders 0x{mask:016x}] | Atlas: {regions} regions, {fog_tiles} fog tiles | Living World: {villages} villages, {roads} roads, {caravans} caravans | Story: {active_bosses} bosses, Hollow Crown {}/7 shards | Sea: {:?} Day {}/{}, {ships} ships{player_line}",
            hc.shards_found,
            season.season,
            season.day_in_season,
            season.season_length_days
        )
    }
}
