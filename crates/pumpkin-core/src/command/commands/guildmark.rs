use guildmark_protocol::d4_story::BossKind;
use pumpkin_util::PermissionLvl;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;

use crate::command::CommandSender;
use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::player::Player;

const DESCRIPTION: &str = "Inspect and drive Guildmark Fusion RPG systems (D2–D6).";
const PERMISSION: &str = "pumpkin:command.guildmark";

fn caller_player<'a>(context: &'a CommandContext<'a>) -> Option<&'a Player> {
    match &context.source.output {
        CommandSender::Player(p) => Some(p.as_ref()),
        _ => None,
    }
}

/// Resolves the anchor position & yaw for a `/guildmark` subcommand: uses the calling player
/// when invoked in-game, or falls back to the first online player when invoked from console
/// (avoiding spawning entities/ships/villages at `(0, 0, 0)` during headless/console control).
fn resolve_command_origin(context: &CommandContext<'_>) -> (Vector3<f64>, f32) {
    if let Some(p) = caller_player(context) {
        return (p.position(), p.living_entity.entity.yaw.load());
    }
    let world = context.source.world();
    let players = world.players.load();
    if let Some(first) = players.first() {
        return (first.position(), first.living_entity.entity.yaw.load());
    }
    (context.source.position, context.source.rotation.x)
}

struct GuildmarkStatusExecutor;

impl CommandExecutor for GuildmarkStatusExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context.source.world();
        let summary = world.guildmark_cmd_status(caller_player(context));
        context
            .source
            .send_feedback(TextComponent::text(summary), false);
        Ok(1)
    }
}

struct GuildmarkSpawnBossExecutor {
    default_kind: Option<BossKind>,
}

impl CommandExecutor for GuildmarkSpawnBossExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context.source.world();
        let kind = if let Some(k) = self.default_kind {
            k
        } else {
            let raw = StringArgumentType::get(context, "kind")?;
            let Some(parsed) = BossKind::from_id_str(raw) else {
                context.source.send_feedback(
                    TextComponent::text(format!(
                        "Unknown boss kind '{raw}'. Expected one of: fallen_warden, hollow_soldier, hill_troll, dusk_rider, renegade, elder_dragon, outlaw_captain, hollow_king"
                    )),
                    false,
                );
                return Ok(0);
            };
            parsed
        };
        let (p, _yaw) = resolve_command_origin(context);
        let spawn_pos = Vector3::new(p.x + 6.0, p.y, p.z);
        let linked_courtier = if kind == BossKind::HollowKing {
            None
        } else {
            world.guildmark_next_unslain_courtier()
        };
        if let Some((enc_id, eid, max_hp)) =
            world.spawn_guildmark_boss(kind, spawn_pos, 1, None, None, linked_courtier)
        {
            context.source.send_feedback(
                TextComponent::text(format!(
                    "Spawned {} (encounter #{enc_id}, entity_id={eid}, scaled_hp={max_hp:.0}) at ({:.1}, {:.1}, {:.1})",
                    kind.default_title(),
                    spawn_pos.x,
                    spawn_pos.y,
                    spawn_pos.z
                )),
                true,
            );
            Ok(1)
        } else {
            context.source.send_feedback(
                TextComponent::text("Guildmark server runtime is not active in this dimension."),
                false,
            );
            Ok(0)
        }
    }
}

struct GuildmarkVillageExecutor;

impl CommandExecutor for GuildmarkVillageExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context.source.world();
        let (origin, _yaw) = resolve_command_origin(context);
        let msg = world
            .guildmark_cmd_materialize_village(origin)
            .unwrap_or_else(|| {
                "Guildmark server runtime is not active in this dimension.".to_owned()
            });
        context
            .source
            .send_feedback(TextComponent::text(msg), true);
        Ok(1)
    }
}

struct GuildmarkCapitalExecutor;

impl CommandExecutor for GuildmarkCapitalExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context.source.world();
        let (origin, _yaw) = resolve_command_origin(context);
        let msg = world
            .guildmark_cmd_materialize_capital(origin)
            .unwrap_or_else(|| {
                "Guildmark server runtime is not active in this dimension.".to_owned()
            });
        context
            .source
            .send_feedback(TextComponent::text(msg), true);
        Ok(1)
    }
}

struct GuildmarkShipExecutor;

impl CommandExecutor for GuildmarkShipExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context.source.world();
        let player = caller_player(context);
        let (origin, yaw) = resolve_command_origin(context);
        let (owner_uuid, owner_name) = player.map_or_else(
            || {
                let players = world.players.load();
                players.first().map_or_else(
                    || {
                        (
                            "00000000-0000-0000-0000-000000000000".to_owned(),
                            context.source.name.clone(),
                        )
                    },
                    |p| (p.gameprofile.id.to_string(), p.gameprofile.name.clone()),
                )
            },
            |p| (p.gameprofile.id.to_string(), p.gameprofile.name.clone()),
        );
        let msg = world
            .guildmark_cmd_launch_ship(&owner_uuid, &owner_name, origin, yaw, player)
            .unwrap_or_else(|| {
                "Guildmark server runtime is not active in this dimension.".to_owned()
            });
        context
            .source
            .send_feedback(TextComponent::text(msg), true);
        Ok(1)
    }
}

struct GuildmarkWonderCompleteExecutor;

impl CommandExecutor for GuildmarkWonderCompleteExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context.source.world();
        let player = caller_player(context);
        let (origin, _yaw) = resolve_command_origin(context);
        let (actor_uuid, actor_name) = player.map_or_else(
            || {
                (
                    "00000000-0000-0000-0000-000000000000".to_owned(),
                    context.source.name.clone(),
                )
            },
            |p| (p.gameprofile.id.to_string(), p.gameprofile.name.clone()),
        );
        let msg = world
            .guildmark_cmd_complete_wonder(player, &actor_uuid, &actor_name, origin)
            .unwrap_or_else(|| {
                "Failed to complete World-Wonder (Guildmark server inactive or empire error)."
                    .to_owned()
            });
        context
            .source
            .send_feedback(TextComponent::text(msg), true);
        Ok(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("guildmark", DESCRIPTION)
            .requires(PERMISSION)
            .then(literal("status").executes(GuildmarkStatusExecutor))
            .then(
                literal("spawn_boss")
                    .executes(GuildmarkSpawnBossExecutor {
                        default_kind: Some(BossKind::FallenWarden),
                    })
                    .then(
                        argument("kind", StringArgumentType::SingleWord).executes(
                            GuildmarkSpawnBossExecutor { default_kind: None },
                        ),
                    ),
            )
            .then(literal("village").executes(GuildmarkVillageExecutor))
            .then(literal("capital").executes(GuildmarkCapitalExecutor))
            .then(literal("ship").executes(GuildmarkShipExecutor))
            .then(literal("wonder_complete").executes(GuildmarkWonderCompleteExecutor)),
    );
}
