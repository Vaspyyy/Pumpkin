#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod alloc_tracker;
pub mod export;
pub mod histogram;
pub mod recorder;
pub mod report;
pub mod spans;
pub mod system_info;

pub use alloc_tracker::{
    AllocStatsSnapshot, SuppressAllocGuard, TrackingAllocator, flush_thread_alloc_deltas,
    is_alloc_tracking_enabled, reset_global_alloc_stats, set_alloc_tracking,
    snapshot_global_alloc_stats, thread_alloc_counters,
};
pub use export::{
    FoldedMetric, to_folded_stacks, to_html, to_json, to_perfetto_json, to_terminal_summary,
    write_report_bundle,
};
pub use histogram::{LatencyHistogram, PercentilesNs};
pub use recorder::{
    ProfileConfig, SpanGuard, TickPhasesNs, TickSample, TraceEvent, add_counter,
    enter_labeled_span, enter_span, flush_current_thread, is_enabled, is_trace_enabled,
    record_tick_sample, start_session, stop_recording,
};
pub use report::{
    CallTreeNode, CategoryStat, CounterStat, DiagnosticFinding, FlatSpanStat, ProfileDiff,
    ProfileReport, SpanDiffRow, ThreadStat, ThreadTrace, TickPhasesMs, TickSummary, build_report,
    diff_reports,
};
pub use spans::{Category, CounterId, SpanId};
pub use system_info::{ProcessDelta, ProcessMetrics};

/// Starts a fresh profiling session with default settings and the given label.
pub fn start(label: impl Into<String>) {
    start_session(ProfileConfig {
        label: label.into(),
        ..ProfileConfig::default()
    });
}

/// Stops recording and builds a complete [`ProfileReport`] (including trace events if captured).
#[must_use]
pub fn stop() -> ProfileReport {
    stop_recording();
    build_report(true)
}

/// Takes a live non-destructive snapshot without stopping the active session.
#[must_use]
pub fn snapshot(include_traces: bool) -> ProfileReport {
    build_report(include_traces)
}

/// Enters a zero-allocation compile-time profiled span for the current lexical scope.
#[macro_export]
macro_rules! profile_scope {
    ($span:expr) => {
        let _pumpkin_profile_guard = $crate::enter_span($span);
    };
}

/// Enters a profiled span with a dynamic `&'static str` sub-label (e.g. entity or block-entity type).
#[macro_export]
macro_rules! profile_labeled {
    ($span:expr, $label:expr) => {
        let _pumpkin_profile_guard = $crate::enter_labeled_span($span, $label);
    };
}

/// Increments a subsystem diagnostic counter by 1 (zero-lock TLS fast path).
#[macro_export]
macro_rules! profile_count {
    ($counter:expr) => {
        $crate::add_counter($counter, 1);
    };
}

/// Increments a subsystem diagnostic counter by `n` (zero-lock TLS fast path).
#[macro_export]
macro_rules! profile_count_add {
    ($counter:expr, $delta:expr) => {
        $crate::add_counter($counter, $delta as u64);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_spans_compute_inclusive_and_self_time() {
        start("unit_test");
        {
            profile_scope!(SpanId::WorldTick);
            std::thread::sleep(std::time::Duration::from_millis(2));
            {
                profile_labeled!(SpanId::EntityTickType, "zombie");
                std::thread::sleep(std::time::Duration::from_millis(3));
                profile_count_add!(CounterId::EntitiesTicked, 5);
            }
        }
        let report = stop();
        assert_eq!(report.label, "unit_test");
        assert!(!report.call_tree.is_empty());
        let world = report
            .flat_spans
            .iter()
            .find(|s| s.span == "world.tick")
            .expect("world.tick span missing");
        let zombie = report
            .flat_spans
            .iter()
            .find(|s| s.name == "entity.tick.type[zombie]")
            .expect("zombie labeled span missing");
        assert!(world.total_ns >= zombie.total_ns);
        assert!(world.self_ns < world.total_ns);
        assert!(
            report
                .counters
                .iter()
                .any(|c| c.name == "entities.ticked" && c.value == 5)
        );

        let html = to_html(&report);
        assert!(html.contains("Pumpkin Profiler"));
        assert!(html.contains("entity.tick.type[zombie]"));

        let perfetto = to_perfetto_json(&report);
        assert!(perfetto.contains("traceEvents"));

        let folded = to_folded_stacks(&report, FoldedMetric::TimeUs);
        assert!(folded.contains("world.tick;entity.tick.type[zombie]"));
    }
}
