use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU32,
    Ordering::{self, Relaxed},
};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use crate::entity::atomic::{AtomicRot3, AtomicVec3, AtomicVec3i};
use bytes::{BufMut, Bytes};
use dashmap::DashMap;
use pumpkin_data::entity::EntityType;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::bedrock::client::CSetActorMotion;
use pumpkin_protocol::bedrock::client::move_actor_delta::{
    CMoveActorDelta, MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
    MOVE_ACTOR_DELTA_FLAG_HAS_X, MOVE_ACTOR_DELTA_FLAG_HAS_Y, MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
    MOVE_ACTOR_DELTA_FLAG_HAS_Z, MOVE_ACTOR_DELTA_FLAG_ON_GROUND,
};
use pumpkin_protocol::bedrock::client::remove_actor::CRemoveActor;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_protocol::java::client::play::{
    CEntityPositionSync, CEntityVelocity, CHeadRot, CMoveMinecartAlongTrack, CRemoveEntities,
    CSetEntityMetadata, CSetEquipment, CSetPassengers, CUpdateEntityPos, CUpdateEntityPosRot,
    CUpdateEntityRot, Metadata, MinecartStep,
};
use pumpkin_protocol::{BClientPacket, ClientPacket};
use pumpkin_util::GameMode;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::{pack_degrees, position::chunk_section_from_pos};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase};
use crate::net::ClientPlatform;
use crate::net::java::JavaClient;
use crate::world::World;
use crate::world::chunker::get_view_distance;

/// Vanilla `VecDeltaCodec.encode`: Java `Math.round` on the 1/4096
fn encode_pos(value: f64) -> i64 {
    (value * 4096.0 + 0.5).floor() as i64
}

#[inline]
const fn pack_chunk_pos(pos: Vector2<i32>) -> i64 {
    ((pos.x as i64) << 32) | (pos.y as u32 as i64)
}

#[inline]
const fn unpack_chunk_pos(packed: i64) -> Vector2<i32> {
    Vector2::new((packed >> 32) as i32, packed as i32)
}

struct FastBroadcastCtx<'a> {
    compression: Option<(usize, u32)>,
    slot_by_entity_id: FxHashMap<i32, usize>,
    fast_clients: Vec<&'a JavaClient>,
}

struct WorkerWireBufs {
    frames: Vec<Vec<u8>>,
    raw_lens: Vec<usize>,
    pkt_counts: Vec<usize>,
    pkt_scratch: Vec<u8>,
    frame_scratch: Vec<u8>,
}

impl WorkerWireBufs {
    fn new(player_count: usize) -> Self {
        Self {
            frames: (0..player_count).map(|_| Vec::new()).collect(),
            raw_lens: vec![0; player_count],
            pkt_counts: vec![0; player_count],
            pkt_scratch: Vec::with_capacity(64),
            frame_scratch: Vec::with_capacity(96),
        }
    }

    fn reset_for(&mut self, player_count: usize) {
        if self.frames.len() < player_count {
            self.frames.resize_with(player_count, Vec::new);
        }
        for buf in self.frames.iter_mut().take(player_count) {
            buf.clear();
        }
        self.raw_lens.clear();
        self.raw_lens.resize(player_count, 0);
        self.pkt_counts.clear();
        self.pkt_counts.resize(player_count, 0);
        self.pkt_scratch.clear();
        self.frame_scratch.clear();
    }
}

struct BatchedSink<'a, 'b> {
    ctx: &'a FastBroadcastCtx<'a>,
    worker: &'b mut WorkerWireBufs,
}

impl BatchedSink<'_, '_> {
    fn emit_java<P: ClientPacket>(&mut self, packet: &P, viewers: &[Arc<Player>]) {
        self.worker.pkt_scratch.clear();
        if JavaClient::write_packet_for_version(
            packet,
            CURRENT_MC_VERSION,
            &mut self.worker.pkt_scratch,
        )
        .is_err()
        {
            return;
        }
        let raw_len = self.worker.pkt_scratch.len();
        self.worker.frame_scratch.clear();
        let pre_framed_ok = pumpkin_protocol::java::packet_encoder::pre_frame_packet_into(
            &self.worker.pkt_scratch,
            self.ctx.compression,
            &mut self.worker.frame_scratch,
        )
        .is_ok();

        let mut fallback_raw: Option<Bytes> = None;
        for viewer in viewers {
            let ClientPlatform::Java(java_client) = viewer.client.as_ref() else {
                continue;
            };
            if pre_framed_ok
                && let Some(&slot) = self
                    .ctx
                    .slot_by_entity_id
                    .get(&viewer.get_entity().entity_id)
            {
                self.worker.frames[slot].extend_from_slice(&self.worker.frame_scratch);
                self.worker.raw_lens[slot] += raw_len;
                self.worker.pkt_counts[slot] += 1;
            } else {
                let data = fallback_raw
                    .get_or_insert_with(|| Bytes::copy_from_slice(&self.worker.pkt_scratch));
                java_client.try_enqueue_packet(data.clone());
            }
        }
    }
}

/// Vanilla `ServerEntity.sendChanges` packet choice.
#[derive(Clone, Copy)]
enum MoveSync {
    Pos(Vector3<i16>),
    Rot,
    PosRot(Vector3<i16>),
    Absolute,
}

impl MoveSync {
    const fn sends_position(self) -> bool {
        !matches!(self, Self::Rot)
    }

    const fn sends_rotation(self) -> bool {
        !matches!(self, Self::Pos(_))
    }
}

#[derive(Clone, Copy)]
struct PlayerViewSnapshot<'a> {
    player: &'a Arc<Player>,
    entity_id: i32,
    pos: Vector3<f64>,
    watched: Cylindrical,
    view_distance: i32,
}

pub struct TrackedEntity {
    pub entity: Arc<dyn EntityBase>,
    pub entity_id: i32,
    pub tracking_range: u32,
    pub update_interval: u32,
    pub track_deltas: bool,
    /// Contiguous list of watching players (deduplicated by `entity_id`).
    seen_by: RwLock<Vec<Arc<Player>>>,
    /// Lock-free viewer count mirror for O(1) empty checks.
    viewer_count: AtomicU32,
    /// Bedrock players in `seen_by`.
    bedrock_watchers: AtomicU32,
    /// Packed `(cx, cz)` bucket currently holding this entity in `EntityTracker::chunk_entities`.
    indexed_chunk: AtomicI64,
    pub last_section_pos: AtomicVec3i,
    pos_dirty: AtomicBool,
    tick_count: AtomicU32,
    teleport_delay: AtomicU32,
    was_on_ground: AtomicBool,
    was_riding: AtomicBool,
    bedrock_pos: AtomicVec3,
    /// Packed pitch, yaw, head yaw.
    bedrock_rot: AtomicRot3,
}

impl TrackedEntity {
    #[must_use]
    pub fn new(
        entity: Arc<dyn EntityBase>,
        range: u32,
        update_interval: u32,
        track_deltas: bool,
    ) -> Self {
        let base = entity.get_entity();
        let entity_id = base.entity_id;
        let pos = base.pos.load();
        let on_ground = base.on_ground.load(Relaxed);
        let bedrock_pos = entity.bedrock_pos();
        let rot = [
            pack_degrees(base.pitch.load()),
            pack_degrees(base.yaw.load()),
            pack_degrees(base.head_yaw.load()),
        ];
        // Vanilla `ServerEntity` ctor: sync state starts at the current values.
        base.last_sent_pos.store(pos);
        base.last_sent_velocity.store(base.velocity.load());
        base.last_sent_pitch.store(rot[0], Relaxed);
        base.last_sent_yaw.store(rot[1], Relaxed);
        base.last_sent_head_yaw.store(rot[2], Relaxed);
        let last_section_pos = chunk_section_from_pos(&base.block_pos.load());
        let initial_chunk = base.chunk_pos.load();
        Self {
            entity,
            entity_id,
            tracking_range: range,
            update_interval,
            track_deltas,
            seen_by: RwLock::new(Vec::new()),
            viewer_count: AtomicU32::new(0),
            bedrock_watchers: AtomicU32::new(0),
            indexed_chunk: AtomicI64::new(pack_chunk_pos(initial_chunk)),
            last_section_pos: AtomicVec3i::new(last_section_pos),
            pos_dirty: AtomicBool::new(false),
            tick_count: AtomicU32::new(0),
            teleport_delay: AtomicU32::new(0),
            was_on_ground: AtomicBool::new(on_ground),
            was_riding: AtomicBool::new(false),
            bedrock_pos: AtomicVec3::new(bedrock_pos),
            bedrock_rot: AtomicRot3::new(rot),
        }
    }

    #[must_use]
    pub fn has_bedrock_watchers(&self) -> bool {
        self.bedrock_watchers.load(Relaxed) > 0
    }

    #[inline]
    #[must_use]
    pub fn has_viewers(&self) -> bool {
        self.viewer_count.load(Relaxed) > 0
    }

    #[must_use]
    pub fn is_seen_by(&self, uuid: &Uuid) -> bool {
        if !self.has_viewers() {
            return false;
        }
        self.seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|p| p.gameprofile.id == *uuid)
    }

    #[inline]
    fn is_seen_by_id(&self, player_entity_id: i32) -> bool {
        if !self.has_viewers() {
            return false;
        }
        self.seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|p| p.get_entity().entity_id == player_entity_id)
    }

    /// Vanilla `ServerEntity.sendChanges`. Non-player entities only.
    pub fn send_changes(&self, world: &World) {
        self.send_changes_inner(world, None);
    }

    fn send_changes_inner(&self, world: &World, mut sink: Option<&mut BatchedSink<'_, '_>>) {
        let entity = self.entity.get_entity();
        if world.bedrock_player_count.load(Relaxed) > 0 {
            self.send_bedrock_move(entity, world);
        }
        let tick = self.tick_count.fetch_add(1, Relaxed);
        let needs_sync = entity.velocity_dirty.swap(false, Ordering::SeqCst);
        // Head yaw stays live every tick, only position/rotation sync is throttled.
        if tick.is_multiple_of(self.update_interval.max(1))
            || needs_sync
            || entity.synched_data.is_dirty()
        {
            let yaw = pack_degrees(entity.yaw.load());
            let pitch = pack_degrees(entity.pitch.load());
            let rot_changed = yaw != entity.last_sent_yaw.load(Relaxed)
                || pitch != entity.last_sent_pitch.load(Relaxed);

            if self.entity.is_passenger() {
                if rot_changed {
                    self.send_move(
                        entity,
                        MoveSync::Rot,
                        yaw,
                        pitch,
                        world,
                        sink.as_deref_mut(),
                    );
                    entity.last_sent_yaw.store(yaw, Relaxed);
                    entity.last_sent_pitch.store(pitch, Relaxed);
                }
                entity.last_sent_pos.store(entity.pos.load());
                entity.send_dirty_entity_data();
                self.was_riding.store(true, Relaxed);
            } else if let Some(steps) = self.entity.minecart_lerp_steps() {
                self.send_minecart_steps(
                    entity,
                    steps,
                    tick,
                    rot_changed,
                    world,
                    sink.as_deref_mut(),
                );
                entity.last_sent_yaw.store(yaw, Relaxed);
                entity.last_sent_pitch.store(pitch, Relaxed);
            } else {
                let pos = entity.pos.load();
                let sync = self.pick_move(entity, pos, tick, rot_changed);
                if needs_sync || self.track_deltas || entity.is_fall_flying() {
                    self.send_motion(entity, world, sink.as_deref_mut());
                }
                if let Some(sync) = sync {
                    self.send_move(entity, sync, yaw, pitch, world, sink.as_deref_mut());
                }
                entity.send_dirty_entity_data();
                if let Some(sync) = sync {
                    if sync.sends_position() {
                        entity.last_sent_pos.store(pos);
                    }
                    if sync.sends_rotation() {
                        entity.last_sent_yaw.store(yaw, Relaxed);
                        entity.last_sent_pitch.store(pitch, Relaxed);
                    }
                }
                self.was_riding.store(false, Relaxed);
            }
        }

        // Vanilla `ServerEntity.sendChanges`: after the needsSync block, `syncVelocity`
        // (`hurtMarked`) sends motion to tracking players (and self, for players).
        if entity.sync_velocity.swap(false, Ordering::SeqCst) {
            self.send_motion(entity, world, sink.as_deref_mut());
        }

        // Java `CHeadRot` is per-tick. Bedrock watchers of this entity get head yaw from
        // `send_bedrock_move` (`MoveActorDelta` HAS_HEAD_YAW), not from this packet.
        let head_yaw = pack_degrees(entity.head_yaw.load());
        if head_yaw != entity.last_sent_head_yaw.load(Relaxed) {
            self.send_java_or_batched(
                &CHeadRot::new(VarInt(self.entity_id), head_yaw),
                world,
                sink,
            );
            entity.last_sent_head_yaw.store(head_yaw, Relaxed);
        }
    }

    #[inline]
    fn send_java_or_batched<P: ClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
        sink: Option<&mut BatchedSink<'_, '_>>,
    ) {
        if !self.has_viewers() {
            return;
        }
        if let Some(sink) = sink {
            let seen_by = self
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen_by.is_empty() {
                sink.emit_java(packet, &seen_by);
            }
        } else {
            self.send_to_tracking_players(packet, world);
        }
    }

    fn pick_move(
        &self,
        entity: &Entity,
        pos: Vector3<f64>,
        tick: u32,
        rot_changed: bool,
    ) -> Option<MoveSync> {
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let base = entity.last_sent_pos.load();
        let send_pos = (pos - base).length_squared() >= f64::from(7.629_394_5e-6f32)
            || tick.is_multiple_of(60);
        let delta = match (
            i16::try_from(encode_pos(pos.x) - encode_pos(base.x)),
            i16::try_from(encode_pos(pos.y) - encode_pos(base.y)),
            i16::try_from(encode_pos(pos.z) - encode_pos(base.z)),
        ) {
            (Ok(x), Ok(y), Ok(z)) => Some(Vector3::new(x, y, z)),
            _ => None,
        };
        let on_ground = entity.on_ground.load(Relaxed);
        let is_arrow = [
            &EntityType::ARROW,
            &EntityType::SPECTRAL_ARROW,
            &EntityType::TRIDENT,
        ]
        .contains(&entity.entity_type);

        match delta {
            Some(delta)
                if !entity.requires_precise_position.load(Relaxed)
                    && teleport_delay <= 400
                    && !self.was_riding.load(Relaxed)
                    && self.was_on_ground.load(Relaxed) == on_ground =>
            {
                if (send_pos && rot_changed) || is_arrow {
                    Some(MoveSync::PosRot(delta))
                } else if send_pos {
                    Some(MoveSync::Pos(delta))
                } else if rot_changed {
                    Some(MoveSync::Rot)
                } else {
                    None
                }
            }
            _ => {
                self.was_on_ground.store(on_ground, Relaxed);
                self.teleport_delay.store(0, Relaxed);
                Some(MoveSync::Absolute)
            }
        }
    }

    /// Vanilla `handleMinecartPosRot`: experimental carts move along their track steps.
    fn send_minecart_steps(
        &self,
        entity: &Entity,
        steps: &Mutex<Vec<MinecartStep>>,
        tick: u32,
        rot_changed: bool,
        world: &World,
        sink: Option<&mut BatchedSink<'_, '_>>,
    ) {
        entity.send_dirty_entity_data();
        let pos = entity.pos.load();
        let steps = std::mem::take(&mut *steps.lock().unwrap_or_else(PoisonError::into_inner));
        let id = VarInt(self.entity_id);
        if steps.is_empty() {
            let velocity = entity.velocity.load();
            // Vanilla never updates `lastSentMovement` here.
            let velocity_changed =
                velocity.squared_distance_to_vec(&entity.last_sent_velocity.load()) > 1.0e-7;
            let pos_changed = (pos - entity.last_sent_pos.load()).length_squared()
                >= f64::from(7.629_394_5e-6f32);
            if pos_changed || tick.is_multiple_of(60) || rot_changed || velocity_changed {
                let step = MinecartStep {
                    position: pos,
                    movement: velocity,
                    yaw: entity.yaw.load(),
                    pitch: entity.pitch.load(),
                    weight: 1.0,
                };
                self.send_java_or_batched(&CMoveMinecartAlongTrack::new(id, &[step]), world, sink);
            }
        } else {
            self.send_java_or_batched(&CMoveMinecartAlongTrack::new(id, &steps), world, sink);
        }
        entity.last_sent_pos.store(pos);
    }

    fn send_motion(&self, entity: &Entity, world: &World, sink: Option<&mut BatchedSink<'_, '_>>) {
        let velocity = entity.velocity.load();
        if entity.velocity_changed_since_sent() {
            entity.last_sent_velocity.store(velocity);
            let je_packet = CEntityVelocity::new(VarInt(self.entity_id), velocity);
            let be_packet = CSetActorMotion {
                target_runtime_id: VarULong(self.entity_id as u64),
                motion: velocity.to_f32_lossy(),
                tick: VarULong(0),
            };
            if let Some(sink) = sink {
                if !self.has_viewers() {
                    return;
                }
                let seen_by = self
                    .seen_by
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if seen_by.is_empty() {
                    return;
                }
                sink.emit_java(&je_packet, &seen_by);
                if self.has_bedrock_watchers() {
                    World::broadcast_bedrock_grouped(
                        &be_packet,
                        seen_by.iter().filter_map(|p| match p.client.as_ref() {
                            ClientPlatform::Bedrock(be_client) => Some(be_client),
                            ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
                        }),
                    );
                }
            } else {
                self.send_to_tracking_players_editioned(&je_packet, &be_packet, world);
            }
        }
    }

    /// Java only -> Bedrock uses [`Self::send_bedrock_move`].
    fn send_move(
        &self,
        entity: &Entity,
        sync: MoveSync,
        yaw: u8,
        pitch: u8,
        world: &World,
        sink: Option<&mut BatchedSink<'_, '_>>,
    ) {
        let on_ground = entity.on_ground.load(Relaxed);
        let id = VarInt(self.entity_id);
        match sync {
            MoveSync::Pos(delta) => {
                self.send_java_or_batched(
                    &CUpdateEntityPos::new(id, delta, on_ground),
                    world,
                    sink,
                );
            }
            MoveSync::Rot => {
                self.send_java_or_batched(
                    &CUpdateEntityRot::new(id, yaw, pitch, on_ground),
                    world,
                    sink,
                );
            }
            MoveSync::PosRot(delta) => self.send_java_or_batched(
                &CUpdateEntityPosRot::new(id, delta, yaw, pitch, on_ground),
                world,
                sink,
            ),
            MoveSync::Absolute => self.send_java_or_batched(
                &CEntityPositionSync::new(
                    id,
                    entity.pos.load(),
                    entity.velocity.load(),
                    entity.yaw.load(),
                    entity.pitch.load(),
                    on_ground,
                ),
                world,
                sink,
            ),
        }
    }

    /// Bedrock -> every tick, only changed fields.
    fn send_bedrock_move(&self, entity: &Entity, world: &World) {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::TrackerBedrockMove);
        let pos = self.entity.bedrock_pos();
        let rot = [
            pack_degrees(entity.pitch.load()),
            pack_degrees(entity.yaw.load()),
            pack_degrees(entity.head_yaw.load()),
        ];
        let last_pos = self.bedrock_pos.load();
        let last_rot = self.bedrock_rot.load();

        let mut flags = 0;
        if !self.entity.is_passenger() {
            for (now, last, flag) in [
                (pos.x, last_pos.x, MOVE_ACTOR_DELTA_FLAG_HAS_X),
                (pos.y, last_pos.y, MOVE_ACTOR_DELTA_FLAG_HAS_Y),
                (pos.z, last_pos.z, MOVE_ACTOR_DELTA_FLAG_HAS_Z),
            ] {
                if (now as f32).to_bits() != (last as f32).to_bits() {
                    flags |= flag;
                }
            }
        }
        for (i, flag) in [
            MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
            MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
            MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW,
        ]
        .into_iter()
        .enumerate()
        {
            if rot[i] != last_rot[i] {
                flags |= flag;
            }
        }
        if flags == 0 {
            return;
        }

        if flags
            & (MOVE_ACTOR_DELTA_FLAG_HAS_X
                | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                | MOVE_ACTOR_DELTA_FLAG_HAS_Z)
            != 0
        {
            self.bedrock_pos.store(pos);
        }
        self.bedrock_rot.store(rot);
        if !self.has_bedrock_watchers() {
            return;
        }
        if entity.on_ground.load(Relaxed) {
            flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
        }
        self.send_to_tracking_players_bedrock(
            &CMoveActorDelta::new(
                VarULong(self.entity_id as u64),
                flags,
                pos.x as f32,
                pos.y as f32,
                pos.z as f32,
                rot[0],
                rot[1],
                rot[2],
            ),
            world,
        );
    }

    fn max_passenger_tracking_range(entity: &Entity, mut max_range: u32) -> u32 {
        if let Ok(passengers) = entity.passengers.try_lock() {
            for passenger in passengers.iter() {
                let p_entity = passenger.get_entity();
                let passenger_range = p_entity.entity_type.client_tracking_range;
                if passenger_range > max_range {
                    max_range = passenger_range;
                }
                max_range = Self::max_passenger_tracking_range(p_entity, max_range);
            }
        }
        max_range
    }

    #[must_use]
    pub fn get_effective_range(&self) -> u32 {
        Self::max_passenger_tracking_range(self.entity.get_entity(), self.tracking_range)
    }

    fn broadcast_to_player(&self, player: &Player) -> bool {
        self.entity.get_player().is_none_or(|target_player| {
            player.gamemode.load() == GameMode::Spectator
                || target_player.gamemode.load() != GameMode::Spectator
        })
    }

    pub fn update_player(&self, player: &Arc<Player>, _world: &World) {
        if player.get_entity().entity_id == self.entity_id {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        if !player
            .watched_section
            .load()
            .is_within_distance(entity_chunk.x, entity_chunk.y)
        {
            self.remove_player(player);
            return;
        }
        let player_pos = player.get_entity().pos.load();
        let player_vd = get_view_distance(player).get() as i32;
        let entity_pos = self.entity.get_entity().pos.load();
        self.update_player_in_view(
            player,
            player_pos,
            player_vd,
            entity_chunk,
            entity_pos,
            self.get_effective_range(),
            true,
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn update_player_in_view(
        &self,
        player: &Arc<Player>,
        player_pos: Vector3<f64>,
        player_vd: i32,
        entity_chunk: Vector2<i32>,
        entity_pos: Vector3<f64>,
        effective_range: u32,
        chunk_changed: bool,
    ) {
        let dx = player_pos.x - entity_pos.x;
        let dz = player_pos.z - entity_pos.z;
        let dist_sq = dx.mul_add(dx, dz * dz);

        let visible_range_blocks = f64::from((effective_range as i32).min(player_vd) * 16);
        let range_sq = visible_range_blocks * visible_range_blocks;

        if dist_sq <= range_sq && self.broadcast_to_player(player) {
            let player_entity_id = player.get_entity().entity_id;
            if !chunk_changed && self.is_seen_by_id(player_entity_id) {
                return;
            }
            // Vanilla `isChunkTracked`: never spawn before the chunk packet.
            if player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_chunk_ready(&entity_chunk)
            {
                if chunk_changed && self.is_seen_by_id(player_entity_id) {
                    return;
                }
                let inserted = {
                    let mut guard = self
                        .seen_by
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard
                        .iter()
                        .any(|p| p.get_entity().entity_id == player_entity_id)
                    {
                        false
                    } else {
                        guard.push(player.clone());
                        self.viewer_count.fetch_add(1, Relaxed);
                        true
                    }
                };
                if inserted {
                    if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
                        self.bedrock_watchers.fetch_add(1, Relaxed);
                    }
                    self.add_pairing(player);
                }
                return;
            }
        }
        self.remove_player(player);
    }

    pub fn update_players(&self, players: &[Arc<Player>], _world: &World) {
        if players.is_empty() {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        for player in players {
            let player_entity = player.get_entity();
            if player_entity.entity_id == self.entity_id {
                continue;
            }
            if !player
                .watched_section
                .load()
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(player);
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            let player_pos = player_entity.pos.load();
            let player_vd = get_view_distance(player).get() as i32;
            self.update_player_in_view(
                player,
                player_pos,
                player_vd,
                entity_chunk,
                entity_pos,
                effective_range,
                true,
            );
        }
    }

    fn update_players_from_snapshots(
        &self,
        snapshots: &[PlayerViewSnapshot<'_>],
        chunk_changed: bool,
    ) {
        if snapshots.is_empty() {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        for snap in snapshots {
            if snap.entity_id == self.entity_id {
                continue;
            }
            if !snap
                .watched
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(snap.player);
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            self.update_player_in_view(
                snap.player,
                snap.pos,
                snap.view_distance,
                entity_chunk,
                entity_pos,
                effective_range,
                chunk_changed,
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn add_pairing(&self, player: &Arc<Player>) {
        player.client.try_enqueue_spawn_packet(&self.entity);
        player.try_restore_vehicle(&self.entity);

        if let Some(target_player) = self.entity.get_player() {
            let skin_parts = target_player.config.load().skin_parts;
            let target_entity = target_player.get_entity();
            let target_id = target_entity.entity_id;

            if let ClientPlatform::Java(client) = player.client.as_ref() {
                let version = CURRENT_MC_VERSION;
                let mut buf = Vec::new();
                for meta in [
                    Metadata::new(
                        pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                        skin_parts,
                    ),
                    Metadata::new(
                        pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                        skin_parts,
                    ),
                ] {
                    let _ = meta.write(&mut buf, &version);
                }
                buf.put_u8(255);
                let meta_packet = CSetEntityMetadata::new(target_id.into(), buf.into());
                if let Ok(packet_data) =
                    JavaClient::serialize_packet_for_version(&meta_packet, version)
                {
                    client.try_enqueue_packet(packet_data);
                }

                let head_yaw = target_entity.head_yaw.load();
                // TODO: use `pumpkin_util::math::pack_degrees`.
                let head_rot_packet = CHeadRot::new(
                    target_id.into(),
                    (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
                );
                if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                    client.try_enqueue_packet(data);
                }
            }
        } else if self.entity.get_living_entity().is_some()
            && let ClientPlatform::Java(client) = player.client.as_ref()
        {
            let head_yaw = self.entity.get_entity().head_yaw.load();
            // TODO: use `pumpkin_util::math::pack_degrees`.
            let head_rot_packet = CHeadRot::new(
                self.entity_id.into(),
                (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
            );
            if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                client.try_enqueue_packet(data);
            }
        }

        let vel = self.entity.get_entity().velocity.load();
        if vel.length_squared() > 1e-4 {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let motion = CEntityVelocity::new(self.entity_id.into(), vel);
                    if let Ok(data) = client.serialize_packet(&motion) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let motion =
                        pumpkin_protocol::bedrock::client::set_actor_motion::CSetActorMotion {
                            target_runtime_id: (self.entity_id as u64).into(),
                            motion: vel.to_f32_lossy(),
                            tick: 0u64.into(),
                        };
                    if let Ok(data) = client.serialize_packet(&motion) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        if let ClientPlatform::Java(client) = player.client.as_ref() {
            let version = CURRENT_MC_VERSION;
            if let Some(non_default) = self
                .entity
                .get_entity()
                .synched_data
                .get_non_default_values_for_version(&version)
            {
                let packet = CSetEntityMetadata::new(self.entity_id.into(), non_default);
                if let Ok(packet_data) = JavaClient::serialize_packet_for_version(&packet, version)
                {
                    client.try_enqueue_packet(packet_data);
                }
            }
        }

        if let Some(living) = self.entity.get_living_entity() {
            if let Ok(equipment_guard) = living.entity_equipment.try_lock() {
                let mut equipment_list = Vec::new();
                for (slot, item_stack) in &equipment_guard.equipment {
                    if !item_stack.is_empty() {
                        equipment_list.push((slot.discriminant(), item_stack.clone()));
                    }
                }
                if !equipment_list.is_empty() {
                    match player.client.as_ref() {
                        ClientPlatform::Java(client) => {
                            let equipment: Vec<(i8, ItemStackSerializer)> = equipment_list
                                .iter()
                                .map(|(slot, stack)| {
                                    (*slot, ItemStackSerializer::from(stack.clone()))
                                })
                                .collect();
                            let packet = CSetEquipment::new(self.entity_id.into(), equipment);
                            if let Ok(data) = client.serialize_packet(&packet) {
                                client.try_enqueue_packet(data);
                            }
                        }
                        ClientPlatform::Bedrock(client) => {
                            use pumpkin_data::data_component_impl::EquipmentSlot;
                            use pumpkin_protocol::bedrock::{
                                client::{
                                    mob_armor_equipment::CMobArmorEquipment,
                                    mob_equipment::CMobEquipment,
                                },
                                network_item::NetworkItemStackDescriptor,
                            };

                            if let Some(main_hand) =
                                equipment_guard.equipment.get(&EquipmentSlot::MAIN_HAND)
                                && !main_hand.is_empty()
                            {
                                let pkt = CMobEquipment {
                                    target_runtime_id: (self.entity_id as u64).into(),
                                    item: main_hand.into(),
                                    slot: 0,
                                    selected_slot: 0,
                                    container_id: 0,
                                };
                                if let Ok(data) = client.serialize_packet(&pkt) {
                                    client.try_enqueue_packet(data);
                                }
                            }
                            if let Some(off_hand) =
                                equipment_guard.equipment.get(&EquipmentSlot::OFF_HAND)
                                && !off_hand.is_empty()
                            {
                                let pkt = CMobEquipment {
                                    target_runtime_id: (self.entity_id as u64).into(),
                                    item: off_hand.into(),
                                    slot: 0,
                                    selected_slot: 0,
                                    container_id: 119,
                                };
                                if let Ok(data) = client.serialize_packet(&pkt) {
                                    client.try_enqueue_packet(data);
                                }
                            }
                            let get_desc = |slot: &EquipmentSlot| {
                                equipment_guard.equipment.get(slot).map_or_else(
                                    NetworkItemStackDescriptor::default,
                                    NetworkItemStackDescriptor::from,
                                )
                            };
                            let has_armor = [
                                &EquipmentSlot::HEAD,
                                &EquipmentSlot::CHEST,
                                &EquipmentSlot::LEGS,
                                &EquipmentSlot::FEET,
                                &EquipmentSlot::BODY,
                            ]
                            .into_iter()
                            .any(|s| {
                                equipment_guard
                                    .equipment
                                    .get(s)
                                    .is_some_and(|stack| !stack.is_empty())
                            });
                            if has_armor {
                                let armor = CMobArmorEquipment {
                                    target_runtime_id: (self.entity_id as u64).into(),
                                    head: get_desc(&EquipmentSlot::HEAD),
                                    chest: get_desc(&EquipmentSlot::CHEST),
                                    legs: get_desc(&EquipmentSlot::LEGS),
                                    feet: get_desc(&EquipmentSlot::FEET),
                                    body: get_desc(&EquipmentSlot::BODY),
                                };
                                if let Ok(data) = client.serialize_packet(&armor) {
                                    client.try_enqueue_packet(data);
                                }
                            }
                        }
                        ClientPlatform::SimulatedPlayer(_) => {}
                    }
                }
            }

            if let Ok(effects_guard) = living.active_effects.try_lock() {
                for effect in effects_guard.values() {
                    let (je_packet, be_packet) = crate::entity::effect::effect_update_packets(
                        self.entity_id,
                        effect,
                        false,
                        pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
                    );
                    player
                        .client
                        .try_enqueue_packet_editioned(&je_packet, &be_packet);
                }
            }
        }

        if let Ok(passengers) = self.entity.get_entity().passengers.try_lock()
            && !passengers.is_empty()
        {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let passenger_ids: Vec<VarInt> = passengers
                        .iter()
                        .map(|p| VarInt(p.get_entity().entity_id))
                        .collect();
                    let packet = CSetPassengers::new(VarInt(self.entity_id), &passenger_ids);
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    for (idx, p) in passengers.iter().enumerate() {
                        let link = pumpkin_protocol::bedrock::client::CSetActorLink {
                            link: pumpkin_protocol::bedrock::client::common::ActorLink {
                                ridden_unique_id: i64::from(self.entity_id).into(),
                                rider_unique_id: i64::from(p.get_entity().entity_id).into(),
                                link_type: if idx == 0 { 1 } else { 2 },
                                immediate: true,
                                rider_initiated: false,
                                vehicle_angular_velocity: 0.0,
                            },
                        };
                        if let Ok(data) = client.serialize_packet(&link) {
                            client.try_enqueue_packet(data);
                        }
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        if let Ok(vehicle_guard) = self.entity.get_entity().vehicle.try_lock()
            && let Some(vehicle) = vehicle_guard.as_ref().and_then(std::sync::Weak::upgrade)
            && let Ok(vehicle_passengers) = vehicle.get_entity().passengers.try_lock()
        {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let passenger_ids: Vec<VarInt> = vehicle_passengers
                        .iter()
                        .map(|p| VarInt(p.get_entity().entity_id))
                        .collect();
                    let packet =
                        CSetPassengers::new(VarInt(vehicle.get_entity().entity_id), &passenger_ids);
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let vehicle_id = vehicle.get_entity().entity_id;
                    for (idx, p) in vehicle_passengers.iter().enumerate() {
                        if p.get_entity().entity_id == self.entity_id {
                            let link = pumpkin_protocol::bedrock::client::CSetActorLink {
                                link: pumpkin_protocol::bedrock::client::common::ActorLink {
                                    ridden_unique_id: i64::from(vehicle_id).into(),
                                    rider_unique_id: i64::from(self.entity_id).into(),
                                    link_type: if idx == 0 { 1 } else { 2 },
                                    immediate: true,
                                    rider_initiated: false,
                                    vehicle_angular_velocity: 0.0,
                                },
                            };
                            if let Ok(data) = client.serialize_packet(&link) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
    }

    pub fn remove_pairing(&self, player: &Player) {
        let entity_ids = [self.entity_id.into()];
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let packet = CRemoveEntities::new(&entity_ids);
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                let packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::SimulatedPlayer(_) => {}
        }
    }

    pub fn broadcast_removed(&self, _world: &World) {
        let had_bedrock = self.bedrock_watchers.swap(0, Relaxed) > 0;
        let seen_by = {
            let mut guard = self
                .seen_by
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.viewer_count.store(0, Relaxed);
            std::mem::take(&mut *guard)
        };
        if seen_by.is_empty() {
            return;
        }
        let entity_ids = [self.entity_id.into()];
        let je_packet = CRemoveEntities::new(&entity_ids);
        World::broadcast_java_players(&je_packet, seen_by.iter());
        if had_bedrock {
            let be_packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
            World::broadcast_bedrock_grouped(
                &be_packet,
                seen_by.iter().filter_map(|p| match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
                }),
            );
        }
    }

    /// Vanilla `TrackedEntity.removePlayer`: despawn on the client, only if it was paired.
    pub fn remove_player(&self, player: &Player) {
        let player_entity_id = player.get_entity().entity_id;
        if !self.is_seen_by_id(player_entity_id) {
            return;
        }
        let removed = {
            let mut guard = self
                .seen_by
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .iter()
                .position(|p| p.get_entity().entity_id == player_entity_id)
                .is_some_and(|idx| {
                    guard.swap_remove(idx);
                    self.viewer_count.fetch_sub(1, Relaxed);
                    true
                })
        };
        if removed {
            if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
                self.bedrock_watchers.fetch_sub(1, Relaxed);
            }
            self.remove_pairing(player);
        }
    }

    /// Forgets the player as a viewer without a removal packet; the client already dropped it.
    pub fn forget_player(&self, player: &Player) {
        let player_entity_id = player.get_entity().entity_id;
        if !self.is_seen_by_id(player_entity_id) {
            return;
        }
        let removed = {
            let mut guard = self
                .seen_by
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .iter()
                .position(|p| p.get_entity().entity_id == player_entity_id)
                .is_some_and(|idx| {
                    guard.swap_remove(idx);
                    self.viewer_count.fetch_sub(1, Relaxed);
                    true
                })
        };
        if removed && matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
            self.bedrock_watchers.fetch_sub(1, Relaxed);
        }
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, packet: &P, _world: &World) {
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(packet, seen_by.iter());
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        _world: &World,
    ) {
        if !self.has_bedrock_watchers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recipients = seen_by.iter().filter_map(|p| {
            if let ClientPlatform::Bedrock(client) = p.client.as_ref() {
                return Some(client);
            }
            None
        });
        World::broadcast_bedrock_grouped(packet, recipients);
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
        _world: &World,
    ) {
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(je_packet, seen_by.iter());
        if self.has_bedrock_watchers() {
            World::broadcast_bedrock_grouped(
                be_packet,
                seen_by.iter().filter_map(|p| match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
                }),
            );
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        self.send_to_tracking_players(packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_send_client_packet(packet);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        self.send_to_tracking_players_editioned(je_packet, be_packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        packet: &P,
        _world: &World,
        filter: F,
    ) {
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(packet, seen_by.iter().filter(|p| filter(p)));
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        _world: &World,
        filter: F,
    ) {
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        if !self.has_bedrock_watchers() {
            World::broadcast_java_players(je_packet, seen_by.iter().filter(|p| filter(p)));
            return;
        }
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in seen_by.iter().filter(|p| filter(p)) {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
        World::broadcast_java_clients(je_packet, java_recipients.into_iter());
        World::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }
}

pub struct EntityTracker {
    pub entity_map: DashMap<i32, Arc<TrackedEntity>>,
    /// Chunk-indexed spatial directory: `(cx, cz)` -> entities residing in that chunk.
    chunk_entities: DashMap<Vector2<i32>, Vec<Arc<TrackedEntity>>>,
    /// Flat list of all tracked entities refreshed lazily on add/remove so `update_all`
    /// avoids scanning every `DashMap` shard each tick.
    flat_cache: RwLock<Vec<Arc<TrackedEntity>>>,
    flat_dirty: AtomicBool,
    /// Persistent pool of per-worker coalesced wire buffers reused across ticks (zero hot allocs).
    wire_pool: Mutex<Vec<WorkerWireBufs>>,
}

impl Default for EntityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl EntityTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entity_map: DashMap::new(),
            chunk_entities: DashMap::new(),
            flat_cache: RwLock::new(Vec::new()),
            flat_dirty: AtomicBool::new(false),
            wire_pool: Mutex::new(Vec::new()),
        }
    }

    fn index_insert(&self, chunk: Vector2<i32>, tracked: &Arc<TrackedEntity>) {
        self.chunk_entities
            .entry(chunk)
            .or_default()
            .push(tracked.clone());
    }

    fn index_remove(&self, chunk: Vector2<i32>, entity_id: i32) {
        let is_empty = self
            .chunk_entities
            .get_mut(&chunk)
            .is_some_and(|mut bucket| {
                if let Some(idx) = bucket.iter().position(|t| t.entity_id == entity_id) {
                    bucket.swap_remove(idx);
                }
                bucket.is_empty()
            });
        if is_empty {
            self.chunk_entities.remove_if(&chunk, |_, v| v.is_empty());
        }
    }

    fn reindex_entity(&self, tracked: &Arc<TrackedEntity>, new_chunk: Vector2<i32>) {
        let new_packed = pack_chunk_pos(new_chunk);
        let old_packed = tracked.indexed_chunk.swap(new_packed, Ordering::AcqRel);
        if old_packed != new_packed {
            self.index_remove(unpack_chunk_pos(old_packed), tracked.entity_id);
            if self.entity_map.contains_key(&tracked.entity_id) {
                self.index_insert(new_chunk, tracked);
            }
        }
    }

    #[must_use]
    pub fn get_tracked_entity(&self, entity_id: i32) -> Option<Arc<TrackedEntity>> {
        self.entity_map.get(&entity_id).map(|r| r.value().clone())
    }

    #[must_use]
    pub fn has_entity_with_id(&self, entity_id: i32) -> bool {
        self.entity_map.contains_key(&entity_id)
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity_id: i32) -> bool {
        self.entity_map
            .get(&entity_id)
            .is_some_and(|t| t.has_viewers())
    }

    pub fn for_each_entity_tracked_by<F: FnMut(&Arc<dyn EntityBase>)>(
        &self,
        player: &Player,
        mut f: F,
    ) {
        for entry in &self.entity_map {
            if entry.value().is_seen_by(&player.gameprofile.id) {
                f(&entry.value().entity);
            }
        }
    }

    pub fn add_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        let entity_type = entity.get_entity().entity_type;
        let range = entity_type.client_tracking_range;
        if range == 0 {
            return;
        }
        let update_interval = entity_type.update_interval;
        let track_deltas = entity_type.track_deltas;
        let entity_id = entity.get_entity().entity_id;

        let tracked = Arc::new(TrackedEntity::new(
            entity.clone(),
            range,
            update_interval,
            track_deltas,
        ));
        let initial_chunk = unpack_chunk_pos(tracked.indexed_chunk.load(Relaxed));
        if let Some(old) = self.entity_map.insert(entity_id, tracked.clone()) {
            self.index_remove(
                unpack_chunk_pos(old.indexed_chunk.load(Relaxed)),
                old.entity_id,
            );
        }
        self.index_insert(initial_chunk, &tracked);
        self.flat_dirty.store(true, Ordering::Release);

        let players = world.players.load();
        tracked.update_players(players.as_ref(), world);
    }

    /// Must only be called after the player's own `CLogin` packet has been sent.
    pub fn pair_new_player_with_tracked_entities(&self, player_arc: &Arc<Player>, world: &World) {
        let entity_id = player_arc.get_entity().entity_id;
        for entry in &self.entity_map {
            if *entry.key() != entity_id {
                entry.value().update_player(player_arc, world);
            }
        }
    }

    /// Vanilla `PlayerList.respawn` -> viewers drop the dead entity, then spawn it fresh.
    pub fn respawn_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        if let Some((_, tracked)) = self.entity_map.remove(&entity.get_entity().entity_id) {
            self.index_remove(
                unpack_chunk_pos(tracked.indexed_chunk.load(Relaxed)),
                tracked.entity_id,
            );
            self.flat_dirty.store(true, Ordering::Release);
            tracked.broadcast_removed(world);
        }
        self.add_entity(entity, world);
    }

    /// Vanilla `PlayerList.respawn` recreates the player -> forget and re-pair it as a viewer.
    pub fn repair_respawned_player(&self, player: &Arc<Player>, world: &World) {
        let entity_id = player.get_entity().entity_id;
        for entry in &self.entity_map {
            if *entry.key() != entity_id {
                entry.value().forget_player(player);
                entry.value().update_player(player, world);
            }
        }
    }

    /// Pairs entities in chunks whose packet was just queued for `player` using the O(1)
    /// chunk spatial index instead of scanning every entity in the world.
    pub fn update_player_chunks(
        &self,
        player: &Arc<Player>,
        world: &World,
        chunks: &[Vector2<i32>],
    ) {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::TrackerUpdatePlayerChunks);
        if chunks.is_empty() {
            return;
        }
        let entity_id = player.get_entity().entity_id;
        let mut candidates = Vec::new();
        for &chunk_pos in chunks {
            let Some(bucket) = self.chunk_entities.get(&chunk_pos) else {
                continue;
            };
            candidates.clear();
            for tracked in bucket.iter() {
                if tracked.entity_id != entity_id {
                    candidates.push(tracked.clone());
                }
            }
            drop(bucket);
            for tracked in &candidates {
                tracked.update_player(player, world);
            }
        }
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase, world: &World) {
        let entity_id = entity.get_entity().entity_id;
        if let Some(player) = entity.get_player() {
            for entry in &self.entity_map {
                entry.value().remove_player(player);
            }
        }

        if let Some((_, tracked)) = self.entity_map.remove(&entity_id) {
            self.index_remove(
                unpack_chunk_pos(tracked.indexed_chunk.load(Relaxed)),
                tracked.entity_id,
            );
            self.flat_dirty.store(true, Ordering::Release);
            tracked.broadcast_removed(world);
        }
    }

    pub fn update_player_position(&self, player: &Arc<Player>, _world: &World) {
        let player_id = player.get_entity().entity_id;
        if let Some(tracked) = self.entity_map.get(&player_id) {
            let new_chunk = player.get_entity().chunk_pos.load();
            if tracked.indexed_chunk.load(Relaxed) == pack_chunk_pos(new_chunk) {
                tracked.pos_dirty.store(true, Relaxed);
            } else {
                let tracked_arc = tracked.value().clone();
                drop(tracked);
                self.reindex_entity(&tracked_arc, new_chunk);
                tracked_arc.pos_dirty.store(true, Relaxed);
            }
        }
    }

    pub fn update_entity_position(&self, entity: &dyn EntityBase, world: &World) {
        if let Some(tracked) = self.entity_map.get(&entity.get_entity().entity_id) {
            let tracked_arc = tracked.value().clone();
            drop(tracked);
            let new_pos = chunk_section_from_pos(&entity.get_entity().block_pos.load());
            tracked_arc.last_section_pos.store(new_pos);
            let new_chunk = entity.get_entity().chunk_pos.load();
            self.reindex_entity(&tracked_arc, new_chunk);
            let players = world.players.load();
            tracked_arc.update_players(players.as_ref(), world);
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn update_all(&self, world: &World) {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::WorldEntityTracker);
        let players = world.players.load();
        let all_snapshots: Vec<PlayerViewSnapshot<'_>> = players
            .iter()
            .map(|player| {
                let entity = player.get_entity();
                PlayerViewSnapshot {
                    player,
                    entity_id: entity.entity_id,
                    pos: entity.pos.load(),
                    watched: player.watched_section.load(),
                    view_distance: get_view_distance(player).get() as i32,
                }
            })
            .collect();

        let tracked_entities: Vec<Arc<TrackedEntity>> = {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::TrackerCollect);
            if self.flat_dirty.swap(false, Ordering::AcqRel) {
                let fresh: Vec<Arc<TrackedEntity>> = self
                    .entity_map
                    .iter()
                    .map(|entry| entry.value().clone())
                    .collect();
                let mut guard = self
                    .flat_cache
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.clone_from(&fresh);
                fresh
            } else {
                self.flat_cache
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            }
        };

        let mut entity_moved = vec![false; tracked_entities.len()];
        let moved_player_ids: FxHashSet<i32> = {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::TrackerMovedPass);
            tracked_entities
                .par_iter()
                .zip(entity_moved.par_iter_mut())
                .filter_map(|(tracked, moved_slot)| {
                    let base = tracked.entity.get_entity();
                    let new_pos = chunk_section_from_pos(&base.block_pos.load());
                    let old_pos = tracked.last_section_pos.load();
                    let section_changed = old_pos != new_pos;
                    let sub_section_moved = tracked.pos_dirty.swap(false, Relaxed);
                    if !section_changed && !sub_section_moved {
                        None
                    } else {
                        *moved_slot = true;
                        let chunk_changed = old_pos.x != new_pos.x || old_pos.z != new_pos.z;
                        if chunk_changed {
                            self.reindex_entity(tracked, Vector2::new(new_pos.x, new_pos.z));
                        }
                        tracked.update_players_from_snapshots(&all_snapshots, chunk_changed);
                        if section_changed {
                            tracked.last_section_pos.store(new_pos);
                        }
                        tracked.entity.get_player().map(|_| tracked.entity_id)
                    }
                })
                .collect()
        };

        if !moved_player_ids.is_empty() {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::TrackerUnmovedPass);
            let moved_snapshots: Vec<PlayerViewSnapshot<'_>> = all_snapshots
                .iter()
                .copied()
                .filter(|snap| moved_player_ids.contains(&snap.entity_id))
                .collect();
            tracked_entities
                .par_iter()
                .zip(entity_moved.par_iter())
                .for_each(|(tracked, &moved)| {
                    if !moved {
                        tracked.update_players_from_snapshots(&moved_snapshots, false);
                    }
                });
        }

        {
            pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::TrackerSendChanges);

            // Build per-tick fast-path Java broadcast table so all mob movement/velocity/head-rot
            // packets coalesce into ONE pre-framed wire buffer per player per tick with zero
            // cross-thread mutex contention or per-packet `Bytes` heap allocations.
            let mut fast_clients: Vec<&JavaClient> = Vec::with_capacity(players.len());
            let mut slot_by_entity_id: FxHashMap<i32, usize> =
                FxHashMap::with_capacity_and_hasher(players.len(), FxBuildHasher);
            let mut common_compression: Option<Option<(usize, u32)>> = None;

            for player in players.iter() {
                if let ClientPlatform::Java(jc) = player.client.as_ref()
                    && jc.can_bypass_packet_sent()
                {
                    let comp = jc.compression();
                    let matches_common = common_compression.map_or_else(
                        || {
                            common_compression = Some(comp);
                            true
                        },
                        |existing| existing == comp,
                    );
                    if matches_common {
                        let slot = fast_clients.len();
                        fast_clients.push(jc);
                        slot_by_entity_id.insert(player.get_entity().entity_id, slot);
                    }
                }
            }

            if fast_clients.is_empty() {
                tracked_entities.par_iter().for_each(|tracked| {
                    if tracked.entity.get_player().is_none() {
                        tracked.send_changes(world);
                    } else if tracked.entity.get_entity().synched_data.is_dirty() {
                        tracked.entity.get_entity().send_dirty_entity_data();
                    }
                });
            } else {
                let n_fast = fast_clients.len();
                let ctx = FastBroadcastCtx {
                    compression: common_compression.flatten(),
                    slot_by_entity_id,
                    fast_clients,
                };

                let worker_bufs: Vec<WorkerWireBufs> = tracked_entities
                    .par_iter()
                    .fold(
                        || {
                            self.wire_pool
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .pop()
                                .map_or_else(
                                    || WorkerWireBufs::new(n_fast),
                                    |mut wb| {
                                        wb.reset_for(n_fast);
                                        wb
                                    },
                                )
                        },
                        |mut worker, tracked| {
                            if tracked.entity.get_player().is_none() {
                                let mut sink = BatchedSink {
                                    ctx: &ctx,
                                    worker: &mut worker,
                                };
                                tracked.send_changes_inner(world, Some(&mut sink));
                            } else if tracked.entity.get_entity().synched_data.is_dirty() {
                                tracked.entity.get_entity().send_dirty_entity_data();
                            }
                            worker
                        },
                    )
                    .collect();

                // Flush ONE coalesced pre-framed wire buffer per fast-path player.
                for (slot, client) in ctx.fast_clients.iter().enumerate() {
                    let mut total_frame_bytes = 0usize;
                    let mut total_raw_len = 0usize;
                    let mut total_pkts = 0usize;
                    for wb in &worker_bufs {
                        total_frame_bytes += wb.frames[slot].len();
                        total_raw_len += wb.raw_lens[slot];
                        total_pkts += wb.pkt_counts[slot];
                    }
                    if total_frame_bytes == 0 {
                        continue;
                    }
                    let mut merged = Vec::with_capacity(total_frame_bytes);
                    for wb in &worker_bufs {
                        if !wb.frames[slot].is_empty() {
                            merged.extend_from_slice(&wb.frames[slot]);
                        }
                    }
                    client.try_enqueue_pre_framed_wire_counted(
                        Bytes::from(merged),
                        total_raw_len,
                        total_pkts,
                    );
                }

                // Return pooled worker buffers for zero-allocation reuse on the next tick.
                self.wire_pool
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend(worker_bufs);
            }
        }
    }
}
