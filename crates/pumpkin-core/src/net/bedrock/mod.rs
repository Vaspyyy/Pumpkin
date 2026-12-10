//! Minimal no-op Bedrock type stub for Java-only builds.
//!
//! Bedrock Edition transport (`NetherNet`/WebRTC/RakNet) is stripped out. This stub keeps
//! `ClientPlatform::Bedrock` type-compatible across untouched upstream gameplay modules without
//! compiling or running any Bedrock code.

#![allow(clippy::unused_async, clippy::missing_const_for_fn)]

use std::{
    io::{Error, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize},
    },
};

use arc_swap::ArcSwap;
use bytes::Bytes;
use crossbeam::atomic::AtomicCell;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_protocol::{
    BClientPacket, RawPacket,
    bedrock::{
        SubClient, client::BedrockRecipe, network_item::ContainerName, server::login::ClientData,
    },
};
use pumpkin_util::version::BedrockMinecraftVersion;
use pumpkin_world::level::SyncChunk;
use tokio::task::JoinHandle;

use crate::{
    entity::player::Player,
    net::{ChunkSendOutcome, DisconnectReason},
    server::Server,
};

#[derive(Default)]
pub struct BedrockVersions;

impl BedrockVersions {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    pub fn unregister(&self, _source: &str) {}

    pub fn register_if<F: FnOnce() -> bool>(
        &self,
        _source: &str,
        _protocols: impl IntoIterator<Item = u32>,
        _check: F,
    ) -> bool {
        false
    }
}

pub mod play {
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_protocol::bedrock::network_item::ContainerName;

    use super::BedrockClient;

    pub(crate) const fn bedrock_inventory_slot(
        _player_screen_slot: i16,
    ) -> Option<(u32, ContainerName, u32)> {
        None
    }

    pub(crate) const fn bedrock_player_inventory_slot(
        _index: usize,
    ) -> Option<(u32, ContainerName, u32)> {
        None
    }

    pub(crate) const fn send_bedrock_inventory_slot(
        _bedrock: &BedrockClient,
        _slot: (u32, ContainerName, u32),
        _stack: &ItemStack,
    ) {
    }
}

pub mod recipe {
    use pumpkin_protocol::bedrock::client::BedrockRecipe;

    #[must_use]
    pub const fn crafting_data(
        _recipe_manager: &crate::server::RecipeManager,
    ) -> Vec<BedrockRecipe> {
        Vec::new()
    }
}

/// Never constructed in Java-only builds; retained as a zero-overhead type stub.
pub struct BedrockClient {
    pub id: u64,
    pub sub_client_id: SubClient,
    pub address: SocketAddr,
    pub player: ArcSwap<Option<Arc<Player>>>,
    pub protocol_version: AtomicU32,
    pub version: AtomicCell<BedrockMinecraftVersion>,
    pub client_data: ArcSwap<Option<Arc<ClientData>>>,
    pub pending_bytes: Arc<AtomicUsize>,
    pub next_form_id: AtomicU32,
    pub inventory_opened: AtomicBool,
    pub input_tick: AtomicU64,
    pub client_delta: AtomicCell<pumpkin_util::math::vector3::Vector3<f64>>,
    pub own_motion_age: AtomicCell<i64>,
    pub own_motion_tick: AtomicU64,
    pub push_residual: std::sync::Mutex<crate::entity::player::client_push::PushResidual>,
    pub teleport_unconfirmed_inputs: AtomicU32,
    pub teleport_sent_pos: AtomicCell<pumpkin_util::math::vector3::Vector3<f32>>,
    pub client_cache_supported: AtomicBool,
}

impl BedrockClient {
    #[inline]
    #[must_use]
    pub const fn is_sub_client(&self) -> bool {
        false
    }

    #[inline]
    pub fn try_kick(&self, _reason: DisconnectReason, _message: String) {}

    #[inline]
    pub async fn kick(&self, _reason: DisconnectReason, _message: String) {}

    #[inline]
    pub async fn kick_explicit(
        &self,
        _reason: DisconnectReason,
        _message: String,
        _skip_message: bool,
        _filtered_message: String,
        _send_packet: bool,
    ) {
    }

    #[inline]
    pub async fn send_chunks(
        &self,
        _chunks: &[SyncChunk],
        _epoch: Option<u32>,
    ) -> ChunkSendOutcome {
        ChunkSendOutcome::default()
    }

    #[inline]
    pub fn set_player(&self, _player: Arc<Player>) {}

    #[inline]
    pub fn clear_player(&self) {}

    #[inline]
    pub async fn enqueue_packet(&self, _packet_data: Bytes) {}

    #[inline]
    pub fn try_enqueue_packet(&self, _packet_data: Bytes) {}

    #[inline]
    pub async fn enqueue_packet_data(&self, _packet_data: Bytes) -> bool {
        false
    }

    #[inline]
    pub fn try_enqueue_packet_data(&self, _packet_data: Bytes) -> bool {
        false
    }

    #[inline]
    pub fn try_queue_packet_data(&self, _packet_data: Bytes) -> bool {
        false
    }

    #[inline]
    pub fn try_enqueue_packet_data_unobserved(&self, _packet_data: Bytes) -> bool {
        false
    }

    #[inline]
    pub fn try_enqueue_raw_packet_direct(&self, _packet_id: u16, _payload: &[u8]) -> bool {
        false
    }

    #[inline]
    pub fn write_raw_packet<P: BClientPacket>(
        _packet: &P,
        _writer: impl Write,
    ) -> Result<(), Error> {
        Ok(())
    }

    #[inline]
    pub async fn write_game_packet<P: BClientPacket>(
        &self,
        _packet: &P,
        _write: impl Write,
    ) -> Result<(), Error> {
        Ok(())
    }

    #[inline]
    pub fn serialize_packet<P: BClientPacket>(&self, _packet: &P) -> Result<Bytes, Error> {
        Ok(Bytes::new())
    }

    #[inline]
    pub async fn send_packet<P: BClientPacket>(&self, _packet: &P) {}

    #[inline]
    pub async fn enqueue_client_packet<P: BClientPacket>(&self, _packet: &P) {}

    #[inline]
    pub fn try_enqueue_client_packet<P: BClientPacket>(&self, _packet: &P) {}

    #[inline]
    pub async fn send_game_packet(&self, _packet_data: Bytes) {}

    #[inline]
    pub async fn close(&self) {}

    #[inline]
    pub async fn await_tasks(&self) {}

    #[inline]
    pub async fn await_close_interrupt(&self) {}

    #[inline]
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        true
    }

    #[inline]
    pub fn enqueue_spawn_packet(&self, _entity: &dyn crate::entity::EntityBase) {}

    #[inline]
    pub fn handle_play_packet(
        self: &Arc<Self>,
        _player: &Arc<Player>,
        _server: &Arc<Server>,
        _packet: &RawPacket,
    ) -> Result<(), Error> {
        Ok(())
    }

    #[inline]
    pub fn tick_network_latency(&self, _player: &Player) {}

    #[inline]
    pub fn spawn_task<F>(&self, _task: F) -> Option<JoinHandle<F::Output>>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        None
    }

    #[inline]
    #[must_use]
    pub const fn dummy_address() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    }
}

#[allow(dead_code)]
const _: fn(&ItemStack, ContainerName, Vec<BedrockRecipe>) = |_, _, _| {};
