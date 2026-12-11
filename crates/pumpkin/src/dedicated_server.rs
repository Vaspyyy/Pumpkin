use std::{
    io::Write,
    process::exit,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use pumpkin::DedicatedServerOptions;
use pumpkin_config::{LoadConfiguration, PumpkinConfig};
use pumpkin_core::{
    PumpkinServer, SERVER_EXIT_CODE, SHOULD_STOP, data::VanillaData, plugin::loader::PluginLoader,
    stop_server,
};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_util::{
    GameMode,
    text::{TextComponent, color::NamedColor},
};
#[cfg(feature = "wasm-plugins")]
use pumpkin_wasm_host::WasmPluginLoader;
use tracing::{debug, info, warn};

const CARGO_PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[allow(clippy::too_many_lines)]
pub async fn run(options: DedicatedServerOptions) {
    let time = Instant::now();

    if let Some(ref world_dir) = options.world_dir {
        let _ = std::fs::create_dir_all(world_dir);
        if let Err(err) = std::env::set_current_dir(world_dir) {
            tracing::error!(
                "Failed to enter sidecar world directory {}: {err}",
                world_dir.display()
            );
            exit(1);
        }
    }

    let exec_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    let mut config = PumpkinConfig::load(&exec_dir);

    if let Some(ref bind_str) = options.bind_addr {
        match bind_str.parse() {
            Ok(addr) => {
                config.advanced.networking.java.enabled = true;
                config.advanced.networking.java.address = addr;
            }
            Err(err) => {
                tracing::error!("Invalid --bind address '{bind_str}': {err}");
                exit(1);
            }
        }
    }
    if let Some(ref seed_override) = options.seed {
        config.basic.seed = pumpkin_util::world_seed::Seed::from(seed_override.as_str());
    }
    if let Some(ref gm_str) = options.gamemode {
        config.basic.default_gamemode = match gm_str.to_ascii_lowercase().as_str() {
            "creative" => GameMode::Creative,
            "adventure" => GameMode::Adventure,
            "spectator" => GameMode::Spectator,
            _ => GameMode::Survival,
        };
    }
    if options.offline {
        config.advanced.networking.java.online_mode = false;
        config.advanced.networking.java.encryption = false;
    }

    if let Some(parent_pid) = options.parent_pid {
        spawn_parent_watchdog(parent_pid);
    }

    if options.init_settings {
        exit(0);
    }

    let vanilla_data = VanillaData::load();

    pumpkin_core::init_logger(&config.advanced);

    if let Some(ref assets_dir) = options.guildmark_assets {
        info!(
            "Guildmark assets corpus configured at {}",
            assets_dir.display()
        );
    }

    if let Some(target_arg) = options.convert_world {
        let anvil_default = match &config.advanced.world.chunk {
            pumpkin_config::chunk::ChunkConfig::Anvil(cfg) => cfg.clone(),
            _ => pumpkin_config::chunk::AnvilChunkConfig::default(),
        };
        let Some(target_config) =
            pumpkin_world::chunk::io::converter::parse_chunk_config(&target_arg, anvil_default)
        else {
            tracing::error!(
                "Unknown chunk format '{target_arg}'. Expected 'pump', 'anvil', or 'linear'."
            );
            exit(1);
        };
        let target_format =
            pumpkin_world::chunk::io::converter::RegionFormat::from_config(&target_config);
        let world_dir = exec_dir.join(config.basic.get_world_path());
        info!(
            "Converting world at {} to {} format...",
            world_dir.display(),
            target_format.name()
        );
        match pumpkin_world::chunk::io::converter::convert_world(&world_dir, &target_config, true) {
            Ok(stats) => {
                info!(
                    "Converted {} region(s) ({} chunk(s)) to {} format in {}ms",
                    stats.regions_converted,
                    stats.chunks_converted,
                    target_format.name(),
                    time.elapsed().as_millis()
                );
                exit(0);
            }
            Err(err) => {
                tracing::error!("World conversion failed: {err}");
                exit(1);
            }
        }
    }

    info!(
        "{}",
        TextComponent::text(format!(
            "Starting {} {} Java Minecraft (Protocol {})",
            TextComponent::text("PunyPumpkin")
                .color_named(NamedColor::Gold)
                .to_pretty_console(),
            TextComponent::text(CARGO_PKG_VERSION.to_string())
                .color_named(NamedColor::Green)
                .to_pretty_console(),
            TextComponent::text(CURRENT_MC_VERSION.protocol_version().to_string())
                .color_named(NamedColor::DarkBlue)
                .to_pretty_console(),
        ))
        .to_pretty_console(),
    );

    debug!(
        "Build info: FAMILY: \"{}\", OS: \"{}\", ARCH: \"{}\", BUILD: \"{}\"",
        std::env::consts::FAMILY,
        std::env::consts::OS,
        std::env::consts::ARCH,
        if cfg!(debug_assertions) {
            "Debug"
        } else {
            "Release"
        }
    );
    if cfg!(debug_assertions) {
        warn!(
            "Pumpkin is running an unoptimized debug build. Do not use this build for performance testing; run `cargo run --release` or use a release binary."
        );
    }
    print_support_links_and_warning();

    #[cfg(feature = "wasm-plugins")]
    let plugin_loaders: Vec<Arc<dyn PluginLoader>> = {
        let wasm_loader = Arc::new(WasmPluginLoader::new(
            config.advanced.plugins.verify_signatures,
        ));
        let native_wit_loader = Arc::new(wasm_loader.native_wit_loader());
        vec![wasm_loader, native_wit_loader]
    };
    #[cfg(not(feature = "wasm-plugins"))]
    let plugin_loaders: Vec<Arc<dyn PluginLoader>> = Vec::new();

    let pumpkin_server = PumpkinServer::new(
        config.basic,
        config.advanced,
        config.telemetry,
        vanilla_data,
        plugin_loaders,
        true,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::error!("{error}");
        exit(1);
    });
    let plugin_wait_time = pumpkin_server.init_plugins().await;

    if options.profile_on_start {
        pumpkin_profiler::start("startup");
        info!("Pumpkin profiler started automatically via --profile-on-start");
    }
    if let Some(addr_str) = options.profile_http.as_deref() {
        match addr_str.parse() {
            Ok(addr) => {
                pumpkin_core::command::commands::profiler::start_profiler_http_server(
                    &pumpkin_server.server.runtime,
                    addr,
                );
            }
            Err(err) => {
                warn!("Invalid --profile-http address '{addr_str}': {err}");
            }
        }
    }

    let time_elapsed = time.elapsed().saturating_sub(plugin_wait_time);

    info!(
        "Started server; took {}",
        TextComponent::text(format!("{}ms", time_elapsed.as_millis()))
            .color_named(NamedColor::Gold)
            .to_pretty_console()
    );
    let advanced_config = &pumpkin_server.server.advanced_config;
    if advanced_config.networking.java.enabled {
        let bound_addr = pumpkin_server
            .bound_java_addr()
            .unwrap_or(advanced_config.networking.java.address);
        info!(
            "Server is now running. Connect using port: {} {}",
            TextComponent::text("Java Edition:")
                .color_named(NamedColor::Yellow)
                .to_pretty_console(),
            TextComponent::text(format!("{bound_addr}"))
                .color_named(NamedColor::DarkBlue)
                .to_pretty_console()
        );

        let snap = pumpkin_server
            .server
            .worlds
            .load()
            .first()
            .map(|w| w.level.guildmark_snapshot);
        let (wg_ver, seed, era, wonders) = snap.map_or((2, 0i64, 1, 0), |s| {
            (
                s.worldgen_version,
                s.seed,
                s.world_era,
                s.built_wonders_mask,
            )
        });
        emit_sidecar_ready(
            bound_addr.port(),
            wg_ver,
            seed,
            era,
            wonders,
            time_elapsed.as_millis(),
            options.ready_file.as_deref(),
        );
    }

    pumpkin_server.start().await;

    info!(
        "{}",
        TextComponent::text("The server has stopped.")
            .color_named(NamedColor::Red)
            .to_pretty_console()
    );

    exit(SERVER_EXIT_CODE.load(Ordering::Acquire));
}

#[expect(
    clippy::print_stdout,
    reason = "machine-readable sidecar readiness signal consumed by guildmark-launcher"
)]
fn emit_sidecar_ready(
    port: u16,
    worldgen_version: u32,
    seed: i64,
    world_era: u8,
    built_wonders_mask: u64,
    boot_ms: u128,
    ready_file: Option<&std::path::Path>,
) {
    if let Some(path) = ready_file {
        let json = format!(
            "{{\"port\":{port},\"worldgen_version\":{worldgen_version},\"seed\":{seed},\"world_era\":{world_era},\"built_wonders_mask\":{built_wonders_mask},\"boot_ms\":{boot_ms}}}\n"
        );
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
    println!(
        "GUILDMARK_READY port={port} worldgen_version={worldgen_version} seed={seed} era={world_era} wonders=0x{built_wonders_mask:x} boot_ms={boot_ms}"
    );
    let _ = std::io::stdout().flush();
}

fn spawn_parent_watchdog(parent_pid: u32) {
    let _ = std::thread::Builder::new()
        .name("Sidecar-Watchdog".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            let proc_path = std::path::PathBuf::from(format!("/proc/{parent_pid}"));
            loop {
                std::thread::sleep(Duration::from_millis(500));
                if SHOULD_STOP.load(Ordering::Acquire) {
                    break;
                }
                #[cfg(target_os = "linux")]
                if !proc_path.exists() {
                    warn!("Parent launcher (pid {parent_pid}) exited; shutting down sidecar cleanly...");
                    stop_server();
                    break;
                }
                #[cfg(not(target_os = "linux"))]
                let _ = parent_pid;
            }
        });
}

fn print_support_links_and_warning() {
    warn!(
        "{}",
        TextComponent::text("Pumpkin is currently under heavy development!")
            .color_named(NamedColor::DarkRed)
            .to_pretty_console(),
    );
    info!(
        "Report issues on {}",
        TextComponent::text("https://github.com/Pumpkin-MC/Pumpkin/issues")
            .color_named(NamedColor::DarkAqua)
            .to_pretty_console()
    );
    info!(
        "Join our {} for community support: {}",
        TextComponent::text("Discord")
            .color_named(NamedColor::DarkBlue)
            .to_pretty_console(),
        TextComponent::text("https://discord.gg/wT8XjrjKkf")
            .color_named(NamedColor::Aqua)
            .to_pretty_console()
    );
    info!(
        "Consider {} to {}",
        TextComponent::text("Donating")
            .color_named(NamedColor::DarkPurple)
            .to_pretty_console(),
        TextComponent::text("https://pumpkinmc.org/donate/")
            .color_named(NamedColor::Gold)
            .to_pretty_console()
    );
}
