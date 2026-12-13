//! Guildmark Fusion Slice D1 server-authoritative combat, stance, Wardfire, Warden's Flask,
//! and Death Purse integration hosted inside `PunyPumpkin`.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use guildmark_protocol::{
    AudioAtmoS2C, CHANNEL_AUDIO_ATMO, CHANNEL_COMBAT, CombatC2S, CombatS2C, MoveId,
    WardfireAction, WeaponClass,
};
use guildmark_server::combat::{
    IncomingDamageContext, IncomingDamageOutcome, StrikeContext, WARDFIRE_FOE_THREAT_RADIUS,
};
use pumpkin_data::attributes::Attributes;
use pumpkin_data::block_properties::CampfireLikeProperties;
use pumpkin_data::damage::DamageType;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::Block;
use pumpkin_protocol::java::client::play::CCustomPayload;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;
use tracing::{info, warn};

use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::net::ClientPlatform;
use crate::world::World;

/// Resolution returned to `LivingEntity::damage_with_context` after Guildmark combat checks.
pub enum GuildmarkDamageIntercept {
    /// Damage was completely negated (dodge i-frames, timed parry, or clean shield guard).
    Cancel,
    /// Damage was modified (e.g., shield guard-break 60% damage leak).
    ReplaceDamage(f32),
    /// Let vanilla damage proceed unchanged.
    Continue,
}

impl World {
    /// Sends a single `guildmark:combat` packet to one Java player and flushes the channel.
    pub fn send_guildmark_combat(&self, player: &Player, msg: &CombatS2C) {
        let bytes = msg.encode();
        player.try_send_client_packet(&CCustomPayload::new(CHANNEL_COMBAT, &bytes));
        if let ClientPlatform::Java(ref java_client) = *player.client {
            java_client.flush_channel();
        }
    }

    /// Broadcasts a `guildmark:combat` packet to every player currently in this world.
    pub fn broadcast_guildmark_combat(&self, msg: &CombatS2C) {
        let bytes = msg.encode();
        let pkt = CCustomPayload::new(CHANNEL_COMBAT, &bytes);
        for player in self.players.load().iter() {
            player.try_send_client_packet(&pkt);
            if let ClientPlatform::Java(ref java_client) = *player.client {
                java_client.flush_channel();
            }
        }
    }

    /// Sends a one-shot `guildmark:audio_atmo` SFX cue to a Java player.
    pub fn send_guildmark_cue(&self, player: &Player, sound_event: &str, volume: f32) {
        let bytes = AudioAtmoS2C::PlayCue {
            sound_event: sound_event.to_owned(),
            volume,
            pitch: 1.0,
            pos: None,
        }
        .encode();
        player.try_send_client_packet(&CCustomPayload::new(CHANNEL_AUDIO_ATMO, &bytes));
    }

    /// Ensures a starter Wardfire shrine exists right beside Overworld spawn (`spawn + (4, 0, 2)`)
    /// so every new Chronicle has an immediately discoverable & interactable Wardfire.
    /// Idempotent across Co-Op joins and server restarts.
    pub fn ensure_starter_wardfire(self: &Arc<Self>, _spawn_pos: Vector3<f64>) {
        if self.dimension != Dimension::OVERWORLD || self.is_flat() {
            return;
        }
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let (cx, cz) = {
            let info = self.level_info.load();
            (info.spawn_x + 4, info.spawn_z + 2)
        };
        let top_y = self.get_top_block(Vector2::new(cx, cz));
        let max_y = self.dimension.min_y + self.dimension.height;
        if top_y <= self.dimension.min_y + 2 || top_y >= max_y - 4 {
            return;
        }
        // If the shrine is already present (either at `top_y` itself or `top_y + 2`), never rebuild!
        let at_top = self.get_block(&BlockPos::new(cx, top_y, cz));
        if at_top == &Block::SOUL_CAMPFIRE || at_top == &Block::CHISELED_DEEPSLATE {
            return;
        }
        let fire_pos = BlockPos::new(cx, top_y + 2, cz);
        if self.get_block(&fire_pos) == &Block::SOUL_CAMPFIRE {
            return;
        }

        // Build a compact 3x3 gilded blackstone dais + chiseled deepslate pedestal + unlit soul campfire.
        for dx in -1..=1 {
            for dz in -1..=1 {
                let p = BlockPos::new(cx + dx, top_y, cz + dz);
                self.set_block_state(&p, Block::GILDED_BLACKSTONE.default_state.id, BlockFlags::NOTIFY_ALL);
                // Clear headroom above dais.
                for dy in 1..=3 {
                    let air_p = BlockPos::new(cx + dx, top_y + dy, cz + dz);
                    self.set_block_state(&air_p, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
                }
            }
        }
        let pedestal_pos = BlockPos::new(cx, top_y + 1, cz);
        self.set_block_state(
            &pedestal_pos,
            Block::CHISELED_DEEPSLATE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        let kindled = gm_srv
            .is_wardfire_kindled(self.dimension.minecraft_name, fire_pos.0.x, fire_pos.0.y, fire_pos.0.z)
            .unwrap_or(false);
        let mut props = CampfireLikeProperties::default(&Block::SOUL_CAMPFIRE);
        props.lit = kindled;
        let campfire_state = props.to_state_id(&Block::SOUL_CAMPFIRE);
        self.set_block_state(&fire_pos, campfire_state, BlockFlags::NOTIFY_ALL);
        info!(
            "Guildmark: Starter Wardfire shrine ready at ({}, {}, {}) kindled={kindled}",
            fire_pos.0.x, fire_pos.0.y, fire_pos.0.z
        );
    }

    /// Returns true if the block at `pos` is a Guildmark Wardfire shrine (`SOUL_CAMPFIRE` on
    /// `CHISELED_DEEPSLATE` pedestal, or already persisted in `chronicle.sqlite::wardfires`).
    pub fn is_wardfire_block(&self, pos: &BlockPos) -> bool {
        let block = self.get_block(pos);
        if block == &Block::SOUL_CAMPFIRE {
            let below = BlockPos::new(pos.0.x, pos.0.y - 1, pos.0.z);
            if self.get_block(&below) == &Block::CHISELED_DEEPSLATE {
                return true;
            }
        }
        self.guildmark_server.as_ref().is_some_and(|gm_srv| {
            gm_srv
                .is_wardfire_kindled(self.dimension.minecraft_name, pos.0.x, pos.0.y, pos.0.z)
                .unwrap_or(false)
        })
    }

    /// Initializes Slice D1 combat state for a newly spawned Java player and pushes initial
    /// `CombatS2C::Vitals` (+ `PurseEvent::Sync` if an unrecovered Death Purse exists).
    pub fn init_guildmark_player_combat(&self, player: &Player) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        match gm_srv.init_player_combat(
            &uuid_str,
            &player.gameprofile.name,
            player.living_entity.entity.entity_id,
        ) {
            Ok((vitals, purse_opt)) => {
                self.send_guildmark_combat(player, &vitals);
                if let Some(purse) = purse_opt {
                    self.send_guildmark_combat(player, &purse);
                }
            }
            Err(err) => {
                warn!(
                    "Guildmark init_player_combat failed for {}: {err}",
                    player.gameprofile.name
                );
            }
        }
    }

    /// Dispatches an incoming `guildmark:combat` C2S payload from a Java player.
    #[allow(clippy::too_many_lines)]
    pub fn handle_guildmark_combat_c2s(self: &Arc<Self>, player: &Arc<Player>, data: &[u8]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let Ok(msg) = CombatC2S::decode(data) else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let held = player.inventory().held_item();
        let weapon_class = if held.is_empty() {
            None
        } else {
            WeaponClass::from_item_key(held.item.registry_key)
        };
        let armor = player
            .living_entity
            .get_attribute_value(&Attributes::ARMOR) as f32;

        match msg {
            CombatC2S::StartMove {
                move_id,
                seq,
                flags,
                yaw_deg,
            } => {
                if let Some(res) = gm_srv.combat_start_move(
                    &uuid_str,
                    move_id,
                    seq,
                    flags,
                    yaw_deg,
                    armor,
                    weapon_class,
                ) {
                    self.send_guildmark_combat(player, &res.move_event);
                    self.send_guildmark_combat(player, &res.vitals);
                    if let Some(cue) = res.sfx_cue {
                        self.send_guildmark_cue(player, cue, 0.85);
                    }
                }
            }
            CombatC2S::ReleaseCharge { seq, charge_ticks } => {
                if let Some(ev) = gm_srv.combat_release_charge(&uuid_str, seq, charge_ticks) {
                    self.broadcast_guildmark_combat(&ev);
                }
            }
            CombatC2S::Strike {
                seq,
                window,
                targets,
            } => {
                let wc = weapon_class.unwrap_or(WeaponClass::StraightSword);
                let attacker_pos = player.position();
                let attacker_yaw = player.living_entity.entity.yaw.load();
                let mut base_damage = player
                    .living_entity
                    .get_attribute_value(&Attributes::ATTACK_DAMAGE) as f32;
                if base_damage <= 1.01
                    && !held.is_empty()
                    && let Some(mods) = held.get_data_component::<pumpkin_data::data_component_impl::AttributeModifiersImpl>()
                {
                    let mut weapon_bonus = 0.0f64;
                    for m in mods.attribute_modifiers.iter() {
                        if m.id == "minecraft:base_attack_damage" {
                            weapon_bonus += m.amount;
                        }
                    }
                    if weapon_bonus > 0.0 {
                        base_damage = (1.0 + weapon_bonus) as f32;
                    }
                }
                for target_id in targets {
                    let Some(target) = self.get_entity_by_id(target_id) else {
                        continue;
                    };
                    let Some(target_living) = target.get_living_entity() else {
                        continue;
                    };
                    let tpos = target.get_entity().pos.load();
                    let tyaw = target.get_entity().yaw.load();
                    let tmax_hp = target_living
                        .get_attribute_value(&Attributes::MAX_HEALTH) as f32;
                    if let Some(hit) = gm_srv.combat_resolve_strike(
                        &uuid_str,
                        Some(seq),
                        window,
                        StrikeContext {
                            attacker_pos: [attacker_pos.x, attacker_pos.y, attacker_pos.z],
                            attacker_yaw_deg: attacker_yaw,
                            target_entity_id: target_id,
                            target_pos: [tpos.x, tpos.y, tpos.z],
                            target_yaw_deg: tyaw,
                            target_max_hp: tmax_hp,
                            base_weapon_damage: base_damage,
                            weapon_class: wc,
                        },
                    ) {
                        if hit.is_critical {
                            target_living
                                .hurt_cooldown
                                .store(0, std::sync::atomic::Ordering::Relaxed);
                        }
                        self.send_guildmark_combat(player, &hit.vitals);
                        if let Some(stagger_ev) = hit.stagger_event {
                            self.broadcast_guildmark_combat(&stagger_ev);
                        }
                        for cue in hit.sfx_cues {
                            self.send_guildmark_cue(player, cue, 0.9);
                        }
                        let _ = target.damage_with_context(
                            target.as_ref(),
                            hit.final_damage,
                            DamageType::PLAYER_ATTACK,
                            None,
                            Some(player.as_ref()),
                            Some(player.as_ref()),
                        );
                        let _ = self.guildmark_route_boss_damage(
                            player,
                            target_id,
                            hit.final_damage,
                            hit.final_damage * 0.85,
                        );
                    }
                }
            }
            CombatC2S::DrinkFlask => {
                let yaw = player.living_entity.entity.yaw.load();
                if let Some(res) = gm_srv.combat_start_move(
                    &uuid_str,
                    MoveId::Drink,
                    0,
                    0,
                    yaw,
                    armor,
                    None,
                ) {
                    self.send_guildmark_combat(player, &res.move_event);
                    self.send_guildmark_combat(player, &res.vitals);
                    if let Some(cue) = res.sfx_cue {
                        self.send_guildmark_cue(player, cue, 0.85);
                    }
                }
            }
            CombatC2S::WardfireInteract { x, y, z, action } => {
                self.execute_wardfire_interaction(player, BlockPos::new(x, y, z), action);
            }
            CombatC2S::ToggleLockOn { target_entity_id } => {
                gm_srv.combat_set_lock_on(&uuid_str, target_entity_id);
            }
            CombatC2S::SetGuard { guarding, yaw_deg } => {
                if let Some(vitals) = gm_srv.combat_set_guard(&uuid_str, guarding, yaw_deg) {
                    self.send_guildmark_combat(player, &vitals);
                }
            }
        }
    }

    /// Right-click hook from `handle_use_item_on`: if `pos` is a Wardfire shrine, kindles or
    /// rests at it and returns `true` to consume vanilla campfire interaction.
    pub fn try_interact_wardfire_block(
        self: &Arc<Self>,
        player: &Arc<Player>,
        pos: &BlockPos,
    ) -> bool {
        if self.guildmark_server.is_none() || !self.is_wardfire_block(pos) {
            return false;
        }
        let kindled = self.guildmark_server.as_ref().is_some_and(|gm_srv| {
            gm_srv
                .is_wardfire_kindled(self.dimension.minecraft_name, pos.0.x, pos.0.y, pos.0.z)
                .unwrap_or(false)
        });
        let action = if kindled {
            WardfireAction::Rest
        } else {
            WardfireAction::Kindle
        };
        self.execute_wardfire_interaction(player, *pos, action);
        true
    }

    /// Executes an authoritative Wardfire action (Kindle / Rest / Wait / Travel) and applies all
    /// world, entity, respawn, block-lighting, and network effects.
    #[allow(clippy::too_many_lines)]
    pub fn execute_wardfire_interaction(
        self: &Arc<Self>,
        player: &Arc<Player>,
        pos: BlockPos,
        action: WardfireAction,
    ) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        let is_solo = self.players.load().len() <= 1;

        // Threat check: any live hostile mob within 16 horizontal blocks and 6 vertical blocks
        // blocks resting/waiting/traveling (underground cave mobs >6 blocks below never block).
        let ppos = player.position();
        let threat_sq = WARDFIRE_FOE_THREAT_RADIUS * WARDFIRE_FOE_THREAT_RADIUS;
        let foe_nearby = self.entities.load().iter().any(|ent| {
            let Some(living) = ent.get_living_entity() else {
                return false;
            };
            if ent.get_player().is_some()
                || living.dead.load(Ordering::Relaxed)
                || living.health.load() <= 0.0
                || ent.get_entity().entity_type.allowed_in_peaceful
            {
                return false;
            }
            let epos = ent.get_entity().pos.load();
            let dx = epos.x - ppos.x;
            let dy = (epos.y - ppos.y).abs();
            let dz = epos.z - ppos.z;
            dy <= 6.0 && (dx * dx + dz * dz) <= threat_sq
        });

        let default_name = self
            .with_guildmark_world(|gm_world| {
                gm_srv
                    .sample_region_at(gm_world, pos.0.x, pos.0.y, pos.0.z)
                    .map(|(_, _, rname)| format!("{rname} Wardfire"))
            })
            .flatten()
            .unwrap_or_else(|| "Wayfarer's Wardfire".to_owned());

        let outcome = match gm_srv.interact_wardfire(
            &uuid_str,
            self.dimension.minecraft_name,
            pos.0.x,
            pos.0.y,
            pos.0.z,
            action,
            &default_name,
            foe_nearby,
            is_solo,
        ) {
            Ok(o) => o,
            Err(err) => {
                warn!("Guildmark Wardfire interaction failed: {err}");
                return;
            }
        };

        // Light the physical SOUL_CAMPFIRE block world-wide when kindled!
        if outcome.newly_kindled {
            let block = self.get_block(&pos);
            if block == &Block::SOUL_CAMPFIRE || block == &Block::CAMPFIRE {
                let mut props = CampfireLikeProperties::default(&Block::SOUL_CAMPFIRE);
                props.lit = true;
                self.set_block_state(
                    &pos,
                    props.to_state_id(&Block::SOUL_CAMPFIRE),
                    BlockFlags::NOTIFY_ALL,
                );
            }
            info!(
                "Guildmark: Wardfire kindled world-wide at ({}, {}, {}) by {}",
                pos.0.x, pos.0.y, pos.0.z, player.gameprofile.name
            );
            let current_day = (self.get_world_age() / 24_000).max(1);
            if let Some(comp_pkt) = gm_srv.with_story_mut(|s| {
                s.record_companion_deed(
                    &uuid_str,
                    guildmark_server::d4_story::CompanionDeed::Kindle,
                    current_day,
                )
            }) {
                self.send_guildmark_channel(
                    player,
                    guildmark_protocol::CHANNEL_STORY,
                    &comp_pkt.encode(),
                );
            }
        }

        if outcome.heal_full {
            let max_hp = player
                .living_entity
                .get_attribute_value(&Attributes::MAX_HEALTH) as f32;
            player.heal(max_hp);
            player.living_entity.entity.extinguish();
        }
        if outcome.clear_effects {
            let _ = player.remove_all_effects();
        }
        if let Some([rx, ry, rz]) = outcome.bind_respawn {
            let _ = player.set_respawn_point(
                self.dimension.clone(),
                BlockPos::new(rx, ry + 1, rz),
                0.0,
                0.0,
                true,
            );
        }
        if let Some(radius) = outcome.reset_foes_radius {
            let r_sq = radius * radius;
            for ent in self.entities.load().iter() {
                if ent.get_player().is_some() {
                    continue;
                }
                let Some(living) = ent.get_living_entity() else {
                    continue;
                };
                if living.dead.load(Ordering::Relaxed)
                    || ent.get_entity().entity_type.allowed_in_peaceful
                {
                    continue;
                }
                if ent.get_entity().pos.load().squared_distance_to_vec(&ppos) <= r_sq {
                    let max_hp = living.get_attribute_value(&Attributes::MAX_HEALTH) as f32;
                    living.heal(max_hp);
                    gm_srv.clear_entity_stance(ent.get_entity().entity_id);
                }
            }
        }
        if let Some(time_of_day) = outcome.set_time_of_day {
            self.set_time_of_day(time_of_day);
        }
        if let Some([tx, ty, tz]) = outcome.travel_to {
            player.request_teleport(
                Vector3::new(f64::from(tx) + 0.5, f64::from(ty), f64::from(tz) + 0.5),
                player.living_entity.entity.yaw.load(),
                player.living_entity.entity.pitch.load(),
            );
        }

        // Notify the acting player (and broadcast WardfireEvent on world-wide kindle so Co-Op peers know!).
        if outcome.newly_kindled {
            self.broadcast_guildmark_combat(&outcome.event);
        } else {
            self.send_guildmark_combat(player, &outcome.event);
        }
        if let Some(ref vitals) = outcome.vitals {
            self.send_guildmark_combat(player, vitals);
        }
        if let Some(cue) = outcome.sfx_cue {
            self.send_guildmark_cue(player, cue, 0.9);
        }
    }

    /// 20 Hz server combat, Warden's Flask healing, stance recovery, and Death Purse pickup tick.
    pub fn tick_guildmark_combat(&self, players: &[Arc<Player>]) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let dim = self.dimension.minecraft_name;

        for player in players {
            // Skip dead players sitting on the death screen so corpses neither tick vitals/flask
            // nor immediately recover the Death Purse they just dropped!
            if player.living_entity.dead.load(Ordering::Relaxed)
                || player.living_entity.health.load() <= 0.0
            {
                continue;
            }
            let uuid_str = player.gameprofile.id.to_string();
            let pos = player.position();
            let sprinting = player.living_entity.entity.sprinting.load(Ordering::Relaxed);
            let on_ground = player.living_entity.entity.on_ground.load(Ordering::Relaxed);

            // Track safe dry ground for Death Purse lava/void fallback (`Purses.kt`).
            let safe_ground = if on_ground {
                let bx = pos.x.floor() as i32;
                let by = pos.y.floor() as i32;
                let bz = pos.z.floor() as i32;
                let feet = self.get_block(&BlockPos::new(bx, by, bz));
                let below = self.get_block(&BlockPos::new(bx, by - 1, bz));
                (feet != &Block::LAVA
                    && feet != &Block::WATER
                    && below != &Block::AIR
                    && below != &Block::LAVA
                    && below != &Block::WATER)
                    .then_some((dim, bx, by, bz))
            } else {
                None
            };

            if let Some(tick_out) = gm_srv.combat_tick_player(&uuid_str, sprinting, safe_ground) {
                if let Some(heal_frac) = tick_out.flask_heal_fraction {
                    let max_hp = player
                        .living_entity
                        .get_attribute_value(&Attributes::MAX_HEALTH) as f32;
                    player.heal((max_hp * heal_frac).max(1.0));
                }
                if let Some(ref vitals) = tick_out.vitals {
                    self.send_guildmark_combat(player, vitals);
                }
                for cue in tick_out.sfx_cues {
                    self.send_guildmark_cue(player, cue, 0.85);
                }
            }

            // Walk-over Death Purse recovery (`<= 1.6` blocks).
            if let Ok(Some(recovery)) =
                gm_srv.check_purse_recovery(&uuid_str, dim, [pos.x, pos.y, pos.z])
            {
                self.send_guildmark_combat(player, &recovery.purse_event);
                self.send_guildmark_combat(player, &recovery.vitals);
                self.send_guildmark_cue(player, recovery.sfx_cue, 0.9);
            }
        }

        // Advance enemy stance/stagger timers & notify clients when staggers clear.
        for stagger_clear in gm_srv.combat_tick_stances() {
            self.broadcast_guildmark_combat(&stagger_clear);
        }
    }

    /// Intercepts incoming damage on a player for Guildmark dodge i-frames, timed directional
    /// parry, shield block stamina / guard-break, and poise stagger.
    pub fn guildmark_intercept_player_damage(
        &self,
        player: &Player,
        raw_damage: f32,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> GuildmarkDamageIntercept {
        let Some(ref gm_srv) = self.guildmark_server else {
            return GuildmarkDamageIntercept::Continue;
        };
        let is_projectile = damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE);
        let is_explosion = damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION);
        let is_melee = !is_projectile
            && !is_explosion
            && source.or(cause).is_some()
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY)
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE)
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_DROWNING)
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FALL);
        let is_dodgeable = is_melee || is_projectile || is_explosion;

        let attacker = cause.or(source);
        let attacker_entity_id = attacker.map(|e| e.get_entity().entity_id);
        let attacker_pos = attacker.map(|e| {
            let p = e.get_entity().pos.load();
            [p.x, p.y, p.z]
        });
        let defender_pos = player.position();
        let defender_yaw = player.living_entity.entity.yaw.load();
        let armor = player
            .living_entity
            .get_attribute_value(&Attributes::ARMOR) as f32;
        let toughness = player
            .living_entity
            .get_attribute_value(&Attributes::ARMOR_TOUGHNESS) as f32;
        let uuid_str = player.gameprofile.id.to_string();

        let Some(outcome) = gm_srv.combat_incoming_damage(
            &uuid_str,
            IncomingDamageContext {
                attacker_entity_id,
                attacker_pos,
                defender_pos: [defender_pos.x, defender_pos.y, defender_pos.z],
                defender_yaw_deg: defender_yaw,
                raw_damage,
                is_dodgeable,
                is_melee,
                is_projectile,
                armor,
                toughness,
            },
        ) else {
            return GuildmarkDamageIntercept::Continue;
        };

        match outcome {
            IncomingDamageOutcome::Dodged => GuildmarkDamageIntercept::Cancel,
            IncomingDamageOutcome::Parried {
                stagger_event,
                vitals,
                sfx_cue,
                ..
            } => {
                if let Some(ev) = stagger_event {
                    self.broadcast_guildmark_combat(&ev);
                }
                self.send_guildmark_combat(player, &vitals);
                self.send_guildmark_cue(player, sfx_cue, 1.0);
                GuildmarkDamageIntercept::Cancel
            }
            IncomingDamageOutcome::Blocked { vitals, sfx_cue } => {
                self.send_guildmark_combat(player, &vitals);
                self.send_guildmark_cue(player, sfx_cue, 0.9);
                GuildmarkDamageIntercept::Cancel
            }
            IncomingDamageOutcome::GuardBroken {
                leaked_damage,
                move_event,
                vitals,
                sfx_cue,
            } => {
                self.send_guildmark_combat(player, &move_event);
                self.send_guildmark_combat(player, &vitals);
                self.send_guildmark_cue(player, sfx_cue, 0.95);
                GuildmarkDamageIntercept::ReplaceDamage(leaked_damage)
            }
            IncomingDamageOutcome::Hit {
                stagger_move,
                vitals,
                sfx_cue,
                ..
            } => {
                if let Some(mv) = stagger_move {
                    self.send_guildmark_combat(player, &mv);
                }
                self.send_guildmark_combat(player, &vitals);
                if let Some(cue) = sfx_cue {
                    self.send_guildmark_cue(player, cue, 0.85);
                }
                GuildmarkDamageIntercept::Continue
            }
        }
    }

    /// Hooks vanilla `Player::attack` into Guildmark weapon-class damage, stance wear, focus gain
    /// (`+1.5`), and Riposte/Backstab criticals, returning the updated damage amount.
    pub fn guildmark_enhance_player_attack(
        &self,
        player: &Player,
        victim: &dyn EntityBase,
        base_damage: f32,
        held_item_key: Option<&str>,
    ) -> f32 {
        let Some(ref gm_srv) = self.guildmark_server else {
            return base_damage;
        };
        let uuid_str = player.gameprofile.id.to_string();
        // Co-Op Party friendly-fire protection (`PARTY_BUFF_FRIENDLY_FIRE_GUARD`).
        if let Some(victim_player) = victim.get_player() {
            let victim_uuid = victim_player.gameprofile.id.to_string();
            if gm_srv.with_story(|s| s.are_party_mates(&uuid_str, &victim_uuid)) {
                return 0.0;
            }
        }
        let Some(target_living) = victim.get_living_entity() else {
            return base_damage;
        };
        let wc = held_item_key
            .and_then(WeaponClass::from_item_key)
            .unwrap_or(WeaponClass::StraightSword);
        let apos = player.position();
        let tpos = victim.get_entity().pos.load();
        let tmax_hp = target_living.get_attribute_value(&Attributes::MAX_HEALTH) as f32;

        let Some(hit) = gm_srv.combat_resolve_strike(
            &uuid_str,
            None,
            0,
            StrikeContext {
                attacker_pos: [apos.x, apos.y, apos.z],
                attacker_yaw_deg: player.living_entity.entity.yaw.load(),
                target_entity_id: victim.get_entity().entity_id,
                target_pos: [tpos.x, tpos.y, tpos.z],
                target_yaw_deg: victim.get_entity().yaw.load(),
                target_max_hp: tmax_hp,
                base_weapon_damage: base_damage,
                weapon_class: wc,
            },
        ) else {
            return base_damage;
        };

        if hit.is_critical {
            target_living
                .hurt_cooldown
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }
        self.send_guildmark_combat(player, &hit.vitals);
        if let Some(stagger_ev) = hit.stagger_event {
            self.broadcast_guildmark_combat(&stagger_ev);
        }
        for cue in hit.sfx_cues {
            self.send_guildmark_cue(player, cue, 0.85);
        }
        let _ = self.guildmark_route_boss_damage(
            player,
            victim.get_entity().entity_id,
            hit.final_damage,
            hit.final_damage * 0.75,
        );
        hit.final_damage
    }

    /// Hooks `LivingEntity::on_death`:
    /// - On Player death: drops Death Purse (lava/void fallback to last safe ground) & forfeits old purse.
    /// - On hostile mob death killed by Player: awards Guild Marks & cleans up stance tracking.
    pub fn guildmark_on_living_death(
        &self,
        dead_entity: &dyn EntityBase,
        damage_type: DamageType,
        killer: Option<&dyn EntityBase>,
    ) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        if let Some(player) = dead_entity.get_player() {
            let pos = player.position();
            let death_pos = [
                pos.x.floor() as i32,
                pos.y.floor() as i32,
                pos.z.floor() as i32,
            ];
            let hazard = damage_type == DamageType::LAVA
                || damage_type == DamageType::OUT_OF_WORLD
                || damage_type == DamageType::IN_FIRE;
            let uuid_str = player.gameprofile.id.to_string();
            if let Ok(Some(outcome)) = gm_srv.on_player_death(
                &uuid_str,
                self.dimension.minecraft_name,
                death_pos,
                hazard,
            ) {
                if let Some(ref purse_ev) = outcome.purse_event {
                    self.send_guildmark_combat(player, purse_ev);
                }
                self.send_guildmark_combat(player, &outcome.vitals);
                self.send_guildmark_cue(player, outcome.sfx_cue, 0.95);
            }
            return;
        }

        gm_srv.clear_entity_stance(dead_entity.get_entity().entity_id);
        if let Some(killer_player) = killer.and_then(EntityBase::get_player)
            && !dead_entity.get_entity().entity_type.allowed_in_peaceful
        {
            let max_hp = dead_entity
                .get_living_entity()
                .map_or(20.0, |l| l.get_attribute_value(&Attributes::MAX_HEALTH));
            let reward = (max_hp.round() as i64).clamp(5, 100);
            let uuid_str = killer_player.gameprofile.id.to_string();
            if let Some((_, vitals)) = gm_srv.award_guild_marks(&uuid_str, reward) {
                self.send_guildmark_combat(killer_player, &vitals);
            }
            self.guildmark_rpg_on_hostile_death(dead_entity, killer_player);
        } else {
            // Ensure Field Bosses killed by environmental damage or `/kill` still resolve cleanly.
            self.guildmark_rpg_on_non_player_boss_death(dead_entity);
        }
    }

    /// Refills stamina, focus, and Warden's Flask charges when a player respawns.
    pub fn guildmark_on_player_respawn(&self, player: &Player) {
        let Some(ref gm_srv) = self.guildmark_server else {
            return;
        };
        let uuid_str = player.gameprofile.id.to_string();
        if let Some(vitals) = gm_srv.on_player_respawn(&uuid_str) {
            self.send_guildmark_combat(player, &vitals);
        }
    }
}
