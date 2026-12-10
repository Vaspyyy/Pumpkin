use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use pumpkin_core::net::java::{JavaReadHalf, JavaWriteHalf};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::config::{CFinishConfig, CKnownPacks};
use pumpkin_protocol::java::client::login::{CLoginSuccess, CSetCompression};
use pumpkin_protocol::java::client::play::{CChunkBatchEnd, CKeepAlive, CLogin, CPlayerPosition};
use pumpkin_protocol::java::packet_decoder::TCPNetworkDecoder;
use pumpkin_protocol::java::packet_encoder::TCPNetworkEncoder;
use pumpkin_protocol::java::server::config::{
    SAcknowledgeFinishConfig, SClientInformationConfig, SKnownPacks,
};
use pumpkin_protocol::java::server::handshake::SHandShake;
use pumpkin_protocol::java::server::login::{SLoginAcknowledged, SLoginStart};
use pumpkin_protocol::java::server::play::{
    SChunkBatch, SConfirmTeleport, SKeepAlive, SPlayerLoaded, SPlayerPosition,
};
use pumpkin_protocol::packet::MultiVersionJavaPacket;
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_protocol::{ClientPacket, ConnectionState, RawPacket, ServerPacket};
use pumpkin_util::math::vector3::Vector3;
use tokio::io::{AsyncWrite, BufReader, BufWriter};
use tokio::net::TcpStream;
use tokio::time::timeout;
use uuid::Uuid;

pub const PACKET_TIMEOUT: Duration = Duration::from_secs(30);

pub struct ProfBot {
    pub name: String,
    pub reader: TCPNetworkDecoder<BufReader<JavaReadHalf>>,
    pub writer: TCPNetworkEncoder<BufWriter<JavaWriteHalf>>,
    pub position: Vector3<f64>,
    pub packets_received: u64,
    pub bytes_received: u64,
}

impl ProfBot {
    pub async fn send_packet<P: ClientPacket + MultiVersionJavaPacket>(
        &mut self,
        packet: &P,
    ) -> Result<(), String> {
        send_framed(&mut self.writer, packet).await
    }

    pub async fn next_packet(&mut self) -> Result<RawPacket, String> {
        match timeout(PACKET_TIMEOUT, self.reader.get_raw_packet()).await {
            Ok(Ok(pkt)) => {
                self.packets_received += 1;
                self.bytes_received += pkt.payload.len() as u64;
                Ok(pkt)
            }
            Ok(Err(err)) => Err(format!("Bot '{}' decode error: {err}", self.name)),
            Err(_) => Err(format!("Bot '{}' timed out", self.name)),
        }
    }

    pub async fn connect_and_join(
        addr: SocketAddr,
        name: &str,
        view_distance: i8,
    ) -> Result<Self, String> {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|err| format!("Bot '{name}' connect failed: {err}"))?;
        let _ = stream.set_nodelay(true);
        let (read_half, write_half) = stream.into_split();
        let mut bot = Self {
            name: name.to_string(),
            reader: TCPNetworkDecoder::new(BufReader::new(Box::new(read_half))),
            writer: TCPNetworkEncoder::new(BufWriter::new(Box::new(write_half))),
            position: Vector3::new(0.0, 65.0, 0.0),
            packets_received: 0,
            bytes_received: 0,
        };

        // 1. Handshake -> Login
        bot.send_packet(&SHandShake {
            protocol_version: VarInt(CURRENT_MC_VERSION.protocol_version()),
            server_address: "127.0.0.1".into(),
            server_port: addr.port(),
            next_state: ConnectionState::Login,
        })
        .await?;

        bot.send_packet(&SLoginStart {
            name: name.into(),
            uuid: Uuid::new_v4(),
        })
        .await?;

        let set_comp_id = CSetCompression::to_id(CURRENT_MC_VERSION);
        let login_success_id = CLoginSuccess::to_id(CURRENT_MC_VERSION);
        loop {
            let pkt = bot.next_packet().await?;
            if pkt.id == set_comp_id {
                let mut slice = &pkt.payload[..];
                let comp = CSetCompression::read(&mut slice, &CURRENT_MC_VERSION)
                    .map_err(|e| format!("Failed to read CSetCompression: {e}"))?;
                if comp.threshold.0 >= 0 {
                    let threshold = comp.threshold.0 as usize;
                    bot.reader.set_compression(threshold);
                    bot.writer.set_compression((threshold, 4));
                }
            } else if pkt.id == login_success_id {
                break;
            }
        }
        bot.send_packet(&SLoginAcknowledged).await?;

        // 2. Configuration
        bot.send_packet(&SClientInformationConfig {
            locale: "en_us",
            view_distance,
            chat_mode: VarInt(0),
            chat_colors: true,
            skin_parts: 0x7F,
            main_hand: VarInt(1),
            text_filtering: false,
            server_listing: true,
        })
        .await?;

        let known_packs_id = CKnownPacks::to_id(CURRENT_MC_VERSION);
        let finish_config_id = CFinishConfig::to_id(CURRENT_MC_VERSION);
        loop {
            let pkt = bot.next_packet().await?;
            if pkt.id == known_packs_id {
                bot.send_packet(&SKnownPacks {
                    known_packs: Vec::new(),
                })
                .await?;
            } else if pkt.id == finish_config_id {
                bot.send_packet(&SAcknowledgeFinishConfig).await?;
                break;
            }
        }

        // 3. Play
        let play_login_id = CLogin::to_id(CURRENT_MC_VERSION);
        let player_pos_id = CPlayerPosition::to_id(CURRENT_MC_VERSION);
        let mut saw_login = false;
        let mut saw_pos = false;
        while !(saw_login && saw_pos) {
            let pkt = bot.next_packet().await?;
            if pkt.id == play_login_id {
                saw_login = true;
            } else if pkt.id == player_pos_id {
                let mut slice = &pkt.payload[..];
                let pos_pkt = CPlayerPosition::read(&mut slice, &CURRENT_MC_VERSION)
                    .map_err(|e| format!("Failed to read CPlayerPosition: {e}"))?;
                bot.position = pos_pkt.position;
                bot.send_packet(&SConfirmTeleport {
                    teleport_id: pos_pkt.teleport_id,
                    position: pos_pkt.position,
                    yaw: pos_pkt.yaw,
                    pitch: pos_pkt.pitch,
                })
                .await?;
                bot.send_packet(&SPlayerLoaded).await?;
                saw_pos = true;
            }
        }

        Ok(bot)
    }

    pub async fn move_to(&mut self, pos: Vector3<f64>) -> Result<(), String> {
        self.position = pos;
        self.send_packet(&SPlayerPosition {
            position: pos,
            collision: 1,
        })
        .await
    }

    /// Drains any queued serverbound packets quickly, acking keep-alives and chunk batches.
    pub async fn drain_some(&mut self, budget: Duration) {
        let keep_alive_id = CKeepAlive::to_id(CURRENT_MC_VERSION);
        let chunk_batch_end_id = CChunkBatchEnd::to_id(CURRENT_MC_VERSION);
        let deadline = tokio::time::Instant::now() + budget;
        while let Ok(Ok(Ok(pkt))) = timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            async { Ok::<_, ()>(self.reader.get_raw_packet().await) },
        )
        .await
        {
            self.packets_received += 1;
            self.bytes_received += pkt.payload.len() as u64;
            if pkt.id == keep_alive_id {
                let mut slice = &pkt.payload[..];
                if let Ok(ka) = CKeepAlive::read(&mut slice, &CURRENT_MC_VERSION) {
                    let _ = self
                        .send_packet(&SKeepAlive {
                            keep_alive_id: ka.keep_alive_id,
                        })
                        .await;
                }
            } else if pkt.id == chunk_batch_end_id {
                let _ = self
                    .send_packet(&SChunkBatch {
                        chunks_per_tick: 16.0,
                    })
                    .await;
            }
        }
    }
}

async fn send_framed<P: ClientPacket + MultiVersionJavaPacket, W: AsyncWrite + Unpin>(
    writer: &mut TCPNetworkEncoder<BufWriter<W>>,
    packet: &P,
) -> Result<(), String> {
    let packet_id = P::to_id(CURRENT_MC_VERSION);
    let mut buf = Vec::with_capacity(64);
    buf.write_var_int(&VarInt(packet_id))
        .map_err(|e| format!("write varint: {e:?}"))?;
    packet
        .write_packet_data(&mut buf, &CURRENT_MC_VERSION)
        .map_err(|e| format!("write packet: {e:?}"))?;
    writer
        .write_packet(Bytes::from(buf))
        .await
        .map_err(|e| format!("encode packet: {e}"))?;
    writer.flush().await.map_err(|e| format!("flush: {e}"))
}
