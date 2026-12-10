use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::report::{CallTreeNode, ProfileReport};

const DASHBOARD_TEMPLATE: &str = include_str!("dashboard.html");

/// Metric encoded in folded-stack flamegraph output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldedMetric {
    /// Microseconds of exclusive self time.
    TimeUs,
    /// Bytes allocated exclusively in each frame.
    AllocBytes,
    /// Allocation count exclusively in each frame.
    AllocCount,
}

/// Serializes a [`ProfileReport`] to pretty JSON (excluding raw trace events to keep it compact).
#[must_use]
pub fn to_json(report: &ProfileReport) -> String {
    let mut compact = report.clone();
    compact.traces.clear();
    serde_json::to_string_pretty(&compact).unwrap_or_else(|_| "{}".to_string())
}

/// Serializes a [`ProfileReport`] into Chrome Trace Event / Perfetto JSON format.
///
/// Open the resulting `.trace.json` file directly in <https://ui.perfetto.dev>.
#[must_use]
pub fn to_perfetto_json(report: &ProfileReport) -> String {
    let mut events = Vec::new();
    for thread in &report.traces {
        events.push(json!({
            "name": "thread_name",
            "ph": "M",
            "pid": 1,
            "tid": thread.thread_id,
            "args": { "name": thread.thread_name },
        }));
        for ev in &thread.events {
            let name = ev.label.as_ref().map_or_else(
                || ev.span.name().to_string(),
                |lbl| format!("{}[{}]", ev.span.name(), lbl),
            );
            events.push(json!({
                "name": name,
                "cat": ev.span.category().as_str(),
                "ph": "X",
                "ts": ev.ts_ns as f64 / 1000.0,
                "dur": ev.dur_ns as f64 / 1000.0,
                "pid": 1,
                "tid": thread.thread_id,
                "args": {
                    "alloc_bytes": ev.alloc_bytes,
                },
            }));
        }
    }
    serde_json::to_string(&json!({ "traceEvents": events })).unwrap_or_else(|_| "{}".to_string())
}

/// Serializes the merged call tree in Brendan Gregg's folded-stack format (`a;b;c <weight>`).
#[must_use]
pub fn to_folded_stacks(report: &ProfileReport, metric: FoldedMetric) -> String {
    fn walk(node: &CallTreeNode, stack: &mut Vec<String>, metric: FoldedMetric, out: &mut String) {
        stack.push(node.display_name.clone());
        let val = match metric {
            FoldedMetric::TimeUs => node.self_ns / 1_000,
            FoldedMetric::AllocBytes => node.self_alloc_bytes,
            FoldedMetric::AllocCount => node.self_allocs,
        };
        if val > 0 {
            let _ = writeln!(out, "{} {val}", stack.join(";"));
        }
        for child in &node.children {
            walk(child, stack, metric, out);
        }
        stack.pop();
    }

    let mut out = String::new();
    let mut stack = Vec::new();
    for root in &report.call_tree {
        walk(root, &mut stack, metric, &mut out);
    }
    out
}

/// Generates a self-contained interactive HTML dashboard with zero external dependencies.
#[must_use]
pub fn to_html(report: &ProfileReport) -> String {
    let mut compact = report.clone();
    compact.traces.clear();
    let json_payload = serde_json::to_string(&compact)
        .unwrap_or_else(|_| "{}".to_string())
        // Prevent accidental script tag termination inside inline JSON.
        .replace("</", "<\\/");
    DASHBOARD_TEMPLATE.replace("__PUMPKIN_PROFILE_DATA__", &json_payload)
}

/// Formats a readable terminal/console summary of a [`ProfileReport`].
#[expect(clippy::too_many_lines)]
#[must_use]
pub fn to_terminal_summary(report: &ProfileReport) -> String {
    let mut out = String::with_capacity(4096);
    let _ = writeln!(
        out,
        "=========================================================================================="
    );
    let _ = writeln!(
        out,
        "  PUMPKIN PROFILER REPORT :: {} (wall: {:.2} ms | span CPU: {:.2} ms)",
        report.label, report.wall_duration_ms, report.total_cpu_span_ms
    );
    let _ = writeln!(
        out,
        "=========================================================================================="
    );
    let _ = writeln!(
        out,
        "  Process:  CPU user {:.1} ms / sys {:.1} ms ({:.2} / {} cores) | RSS {:.1} MiB (Peak {:.1} MiB)",
        report.process.cpu_user_ms,
        report.process.cpu_sys_ms,
        report.process.effective_cores_used,
        report.process.logical_cpus,
        bytes_to_mib(report.process.end_rss_bytes),
        bytes_to_mib(report.process.peak_rss_bytes),
    );
    let _ = writeln!(
        out,
        "  Threads:  {} OS threads | Ctx switches: {} voluntary, {} involuntary | Page faults: {} minor",
        report.process.thread_count,
        report.process.voluntary_ctxt_switches,
        report.process.involuntary_ctxt_switches,
        report.process.minor_page_faults,
    );
    if report.alloc.tracking_installed {
        let _ = writeln!(
            out,
            "  Heap:     {} allocs ({:.0}/s) | {:.2} MiB total ({:.1} MiB/s) | Peak live {:.2} MiB | Reallocs {}",
            report.alloc.alloc_count,
            report.allocs_per_sec,
            bytes_to_mib(report.alloc.alloc_bytes),
            report.alloc_rate_mb_per_sec,
            bytes_to_mib(report.alloc.peak_live_bytes),
            report.alloc.realloc_count,
        );
    }

    if report.tick_summary.tick_count > 0 {
        let ts = &report.tick_summary;
        let _ = writeln!(
            out,
            "  Ticks:    {} ticks | avg {:.2} ms | p50 {:.2} ms | p95 {:.2} ms | p99 {:.2} ms | max {:.2} ms | >50ms: {} ({:.1}%)",
            ts.tick_count,
            ts.avg_mspt,
            ts.p50_mspt,
            ts.p95_mspt,
            ts.p99_mspt,
            ts.max_mspt,
            ts.over_50ms_ticks,
            ts.over_50ms_pct,
        );
        let p = &ts.avg_phases_ms;
        let _ = writeln!(
            out,
            "  Phases:   pre={:.2}ms pkt={:.2}ms active={:.2}ms env={:.2}ms chunks={:.2}ms players={:.2}ms plan={:.2}ms ent={:.2}ms trk={:.2}ms be={:.2}ms tail={:.2}ms",
            p.pre_tick,
            p.inbound_packets,
            p.active_chunks,
            p.env_and_raids,
            p.chunks_tick,
            p.players,
            p.entities_plan,
            p.entities_tick,
            p.entity_tracker,
            p.block_entities,
            p.tail_flush,
        );
    }

    let _ = writeln!(out, "\n--- Category Breakdown (Self Time) ---");
    for cat in &report.categories {
        let _ = writeln!(
            out,
            "  {:<14} {:6.2}%  {:9.2} ms  {:10} calls  {:9.2} MiB ({} allocs)",
            cat.category,
            cat.self_pct,
            cat.self_ns as f64 / 1_000_000.0,
            cat.calls,
            bytes_to_mib(cat.self_alloc_bytes),
            cat.self_allocs,
        );
    }

    let _ = writeln!(out, "\n--- Top 25 Hotspots (by Self Time) ---");
    let _ = writeln!(
        out,
        "  {:<42} {:>6} {:>9} {:>9} {:>9} {:>8} {:>9} {:>10}",
        "Span", "Self%", "Self ms", "Tot ms", "Calls", "Avg us", "P99 us", "Alloc MiB"
    );
    for span in report.flat_spans.iter().take(25) {
        let _ = writeln!(
            out,
            "  {:<42} {:5.1}% {:9.2} {:9.2} {:9} {:8.1} {:9.1} {:10.2}",
            truncate(&span.name, 42),
            span.self_pct,
            span.self_ns as f64 / 1_000_000.0,
            span.total_ns as f64 / 1_000_000.0,
            span.calls,
            span.avg_ns / 1000.0,
            span.percentiles.p99_ns as f64 / 1000.0,
            bytes_to_mib(span.total_alloc_bytes),
        );
    }

    if report.alloc.tracking_installed {
        let mut by_alloc = report.flat_spans.clone();
        by_alloc.sort_by_key(|a| std::cmp::Reverse(a.self_alloc_bytes));
        let _ = writeln!(out, "\n--- Top 12 Allocation Hotspots (by Self Bytes) ---");
        let _ = writeln!(
            out,
            "  {:<42} {:>10} {:>10} {:>10} {:>10}",
            "Span", "Self MiB", "Tot MiB", "SelfAlloc", "B/call"
        );
        for span in by_alloc.iter().filter(|s| s.self_alloc_bytes > 0).take(12) {
            let _ = writeln!(
                out,
                "  {:<42} {:10.2} {:10.2} {:10} {:10.1}",
                truncate(&span.name, 42),
                bytes_to_mib(span.self_alloc_bytes),
                bytes_to_mib(span.total_alloc_bytes),
                span.self_allocs,
                span.alloc_bytes_per_call,
            );
        }
    }

    if !report.counters.is_empty() {
        let _ = writeln!(out, "\n--- Diagnostic Counters ---");
        for c in &report.counters {
            let _ = writeln!(
                out,
                "  {:<38} {:>12} {:<8} ({:>10.1}/s)  {}",
                c.name, c.value, c.unit, c.per_second, c.description
            );
        }
    }

    if !report.diagnostics.is_empty() {
        let _ = writeln!(out, "\n--- Automated Bottleneck Diagnostics ---");
        for d in &report.diagnostics {
            let _ = writeln!(out, "  [{}] ({}) {}", d.severity, d.subsystem, d.title);
            let _ = writeln!(out, "      Evidence: {}", d.evidence);
            let _ = writeln!(out, "      Fix:      {}", d.recommendation);
        }
    }

    out
}

/// Bundle paths written by [`write_report_bundle`].
#[derive(Debug, Clone)]
pub struct ExportedBundle {
    pub html_path: PathBuf,
    pub json_path: PathBuf,
    pub perfetto_path: Option<PathBuf>,
    pub folded_time_path: PathBuf,
    pub folded_alloc_path: PathBuf,
}

/// Writes HTML dashboard, JSON summary, folded flamegraphs, and optional Perfetto trace to `dir`.
pub fn write_report_bundle(
    report: &ProfileReport,
    dir: &Path,
    stem: &str,
) -> std::io::Result<ExportedBundle> {
    std::fs::create_dir_all(dir)?;
    let html_path = dir.join(format!("{stem}.html"));
    let json_path = dir.join(format!("{stem}.json"));
    let folded_time_path = dir.join(format!("{stem}.time.folded"));
    let folded_alloc_path = dir.join(format!("{stem}.alloc.folded"));

    std::fs::write(&html_path, to_html(report))?;
    std::fs::write(&json_path, to_json(report))?;
    std::fs::write(
        &folded_time_path,
        to_folded_stacks(report, FoldedMetric::TimeUs),
    )?;
    std::fs::write(
        &folded_alloc_path,
        to_folded_stacks(report, FoldedMetric::AllocBytes),
    )?;

    let perfetto_path = if report.traces.is_empty() {
        None
    } else {
        let path = dir.join(format!("{stem}.trace.json"));
        std::fs::write(&path, to_perfetto_json(report))?;
        Some(path)
    };

    Ok(ExportedBundle {
        html_path,
        json_path,
        perfetto_path,
        folded_time_path,
        folded_alloc_path,
    })
}

fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max.saturating_sub(3)])
    }
}
