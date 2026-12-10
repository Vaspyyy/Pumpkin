use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::command::argument_builder::{ArgumentBuilder, command, literal};
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Comprehensive CPU, latency, allocation, and subsystem profiler.";
const PERMISSION: &str = "pumpkin:command.profiler";
const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:9464";

static WEB_SERVER_STARTED: AtomicBool = AtomicBool::new(false);

fn profile_output_dir() -> PathBuf {
    std::env::var("PUMPKIN_PROFILE_DIR").map_or_else(|_| PathBuf::from("profiles"), PathBuf::from)
}

fn timestamp_stem(prefix: &str) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{prefix}-{secs}")
}

/// Spawns the live Axum HTTP profiler dashboard server on `addr`.
pub fn start_profiler_http_server(runtime: &tokio::runtime::Handle, addr: SocketAddr) -> bool {
    if WEB_SERVER_STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    runtime.spawn(async move {
        let listener = match TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(err) => {
                error!("Failed to bind profiler HTTP server on {addr}: {err}");
                WEB_SERVER_STARTED.store(false, Ordering::Release);
                return;
            }
        };
        info!("Pumpkin Profiler live web dashboard listening on http://{addr}");
        let app = Router::new()
            .route("/", get(http_dashboard))
            .route("/api/report", get(http_json))
            .route("/api/perfetto", get(http_perfetto))
            .route("/api/folded/time", get(http_folded_time))
            .route("/api/folded/alloc", get(http_folded_alloc))
            .route("/api/start", post(http_start))
            .route("/api/stop", post(http_stop));
        if let Err(err) = axum::serve(listener, app).await {
            error!("Profiler HTTP server error: {err}");
        }
        WEB_SERVER_STARTED.store(false, Ordering::Release);
    });
    true
}

async fn http_dashboard() -> Html<String> {
    let report = pumpkin_profiler::snapshot(false);
    Html(pumpkin_profiler::to_html(&report))
}

async fn http_json() -> Response {
    let report = pumpkin_profiler::snapshot(false);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        pumpkin_profiler::to_json(&report),
    )
        .into_response()
}

async fn http_perfetto() -> Response {
    let report = pumpkin_profiler::snapshot(true);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        pumpkin_profiler::to_perfetto_json(&report),
    )
        .into_response()
}

async fn http_folded_time() -> Response {
    let report = pumpkin_profiler::snapshot(false);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        pumpkin_profiler::to_folded_stacks(&report, pumpkin_profiler::FoldedMetric::TimeUs),
    )
        .into_response()
}

async fn http_folded_alloc() -> Response {
    let report = pumpkin_profiler::snapshot(false);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        pumpkin_profiler::to_folded_stacks(&report, pumpkin_profiler::FoldedMetric::AllocBytes),
    )
        .into_response()
}

async fn http_start() -> Response {
    pumpkin_profiler::start("live-http");
    (StatusCode::OK, "started\n").into_response()
}

async fn http_stop() -> Response {
    let report = pumpkin_profiler::stop();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        pumpkin_profiler::to_json(&report),
    )
        .into_response()
}

struct ProfilerStartExecutor;

impl CommandExecutor for ProfilerStartExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        pumpkin_profiler::start("manual");
        context.source.send_feedback(
            TextComponent::text(
                "Started Pumpkin full profiler (CPU, latency histograms, allocations, counters, Perfetto trace).",
            ),
            false,
        );
        Ok(1)
    }
}

struct ProfilerStopExecutor;

impl CommandExecutor for ProfilerStopExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let report = pumpkin_profiler::stop();
        let dir = profile_output_dir();
        let stem = timestamp_stem("profiler");
        let summary = pumpkin_profiler::to_terminal_summary(&report);
        match pumpkin_profiler::write_report_bundle(&report, &dir, &stem) {
            Ok(bundle) => {
                context.source.send_feedback(
                    TextComponent::text(format!(
                        "Stopped profiler. Exported:\n  HTML: {}\n  JSON: {}\n  Folded: {}\n{}\n{summary}",
                        bundle.html_path.display(),
                        bundle.json_path.display(),
                        bundle.folded_time_path.display(),
                        bundle.perfetto_path.as_ref().map_or_else(
                            String::new,
                            |p| format!("  Perfetto: {}", p.display())
                        )
                    )),
                    false,
                );
            }
            Err(err) => {
                context.source.send_feedback(
                    TextComponent::text(format!(
                        "Stopped profiler (failed to write bundle: {err}):\n{summary}"
                    )),
                    false,
                );
            }
        }
        Ok(1)
    }
}

struct ProfilerReportExecutor;

impl CommandExecutor for ProfilerReportExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let report = pumpkin_profiler::snapshot(false);
        context.source.send_feedback(
            TextComponent::text(pumpkin_profiler::to_terminal_summary(&report)),
            false,
        );
        Ok(1)
    }
}

struct ProfilerExportExecutor;

impl CommandExecutor for ProfilerExportExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let report = pumpkin_profiler::snapshot(true);
        let dir = profile_output_dir();
        let stem = timestamp_stem("snapshot");
        match pumpkin_profiler::write_report_bundle(&report, &dir, &stem) {
            Ok(bundle) => {
                context.source.send_feedback(
                    TextComponent::text(format!(
                        "Exported live profile snapshot:\n  HTML: {}\n  JSON: {}",
                        bundle.html_path.display(),
                        bundle.json_path.display()
                    )),
                    false,
                );
            }
            Err(err) => {
                context.source.send_feedback(
                    TextComponent::text(format!("Failed to export snapshot: {err}")),
                    false,
                );
            }
        }
        Ok(1)
    }
}

struct ProfilerEntitiesExecutor;

impl CommandExecutor for ProfilerEntitiesExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let report = pumpkin_profiler::snapshot(false);
        let mut out = String::from("Top Entity Types (Total ms / Calls / Avg us / Alloc KiB):\n");
        if let Some(group) = report.labeled_groups.get("entity.tick.type") {
            for s in group.iter().take(20) {
                use std::fmt::Write as _;
                let _ = writeln!(
                    out,
                    "  {:<24} {:8.2} ms  {:7} calls  {:7.1} us  {:8.1} KiB",
                    s.label.as_deref().unwrap_or("?"),
                    s.total_ns as f64 / 1_000_000.0,
                    s.calls,
                    s.avg_ns / 1000.0,
                    s.total_alloc_bytes as f64 / 1024.0
                );
            }
        } else {
            out.push_str("  (no entity ticks recorded — run `/profiler start` first)\n");
        }
        context
            .source
            .send_feedback(TextComponent::text(out), false);
        Ok(1)
    }
}

struct ProfilerDiagnosticsExecutor;

impl CommandExecutor for ProfilerDiagnosticsExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let report = pumpkin_profiler::snapshot(false);
        let mut out = String::from("Automated Bottleneck Diagnostics:\n");
        if report.diagnostics.is_empty() {
            out.push_str("  No diagnostics triggered.\n");
        } else {
            use std::fmt::Write as _;
            for d in &report.diagnostics {
                let _ = writeln!(out, "  [{}] ({}) {}", d.severity, d.subsystem, d.title);
                let _ = writeln!(out, "      {}", d.evidence);
                let _ = writeln!(out, "      -> {}", d.recommendation);
            }
        }
        context
            .source
            .send_feedback(TextComponent::text(out), false);
        Ok(1)
    }
}

struct ProfilerWebExecutor;

impl CommandExecutor for ProfilerWebExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let addr: SocketAddr = DEFAULT_HTTP_ADDR
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 9464)));
        let started = start_profiler_http_server(&context.server().runtime, addr);
        let msg = if started {
            format!("Started live profiler dashboard at http://{addr}")
        } else {
            format!("Live profiler dashboard is already running at http://{addr}")
        };
        context
            .source
            .send_feedback(TextComponent::text(msg), false);
        Ok(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Four),
    ));

    dispatcher.register(
        command("profiler", DESCRIPTION)
            .requires(PERMISSION)
            .then(literal("start").executes(ProfilerStartExecutor))
            .then(literal("stop").executes(ProfilerStopExecutor))
            .then(literal("report").executes(ProfilerReportExecutor))
            .then(literal("export").executes(ProfilerExportExecutor))
            .then(literal("entities").executes(ProfilerEntitiesExecutor))
            .then(literal("diagnostics").executes(ProfilerDiagnosticsExecutor))
            .then(literal("web").executes(ProfilerWebExecutor)),
    );
}
