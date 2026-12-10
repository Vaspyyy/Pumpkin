use std::sync::atomic::Ordering;

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::alloc_tracker::{AllocStatsSnapshot, SuppressAllocGuard, snapshot_global_alloc_stats};
use crate::histogram::{LatencyHistogram, PercentilesNs};
use crate::recorder::{
    CallNode, ChildKey, GLOBAL_REGISTRY, SESSION_EPOCH, TickPhasesNs, TickSample, TraceEvent,
    flush_current_thread,
};
use crate::spans::{Category, CounterId, SpanId};
use crate::system_info::{ProcessDelta, ProcessMetrics};

/// Serializable hierarchical call-tree node (merged across all threads).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallTreeNode {
    pub id: u32,
    pub span: String,
    pub label: Option<String>,
    pub display_name: String,
    pub category: String,
    pub color: String,
    pub calls: u64,
    pub total_ns: u64,
    pub self_ns: u64,
    pub total_allocs: u64,
    pub self_allocs: u64,
    pub total_alloc_bytes: u64,
    pub self_alloc_bytes: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    pub percentiles: PercentilesNs,
    pub children: Vec<Self>,
}

/// Flat aggregated metrics for one span (or span + label).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlatSpanStat {
    pub name: String,
    pub span: String,
    pub label: Option<String>,
    pub category: String,
    pub color: String,
    pub calls: u64,
    pub total_ns: u64,
    pub self_ns: u64,
    pub self_pct: f64,
    pub avg_ns: f64,
    pub min_ns: u64,
    pub max_ns: u64,
    pub percentiles: PercentilesNs,
    pub total_allocs: u64,
    pub self_allocs: u64,
    pub total_alloc_bytes: u64,
    pub self_alloc_bytes: u64,
    pub alloc_bytes_per_call: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryStat {
    pub category: String,
    pub color: String,
    pub self_ns: u64,
    pub self_pct: f64,
    pub self_allocs: u64,
    pub self_alloc_bytes: u64,
    pub calls: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadStat {
    pub thread_id: u64,
    pub thread_name: String,
    pub active_ns: u64,
    pub active_pct_of_wall: f64,
    pub total_allocs: u64,
    pub total_alloc_bytes: u64,
    pub top_spans: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CounterStat {
    pub name: String,
    pub value: u64,
    pub per_second: f64,
    pub per_tick: f64,
    pub unit: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TickSummary {
    pub tick_count: usize,
    pub avg_mspt: f64,
    pub min_mspt: f64,
    pub p50_mspt: f64,
    pub p95_mspt: f64,
    pub p99_mspt: f64,
    pub max_mspt: f64,
    pub effective_tps: f64,
    pub over_50ms_ticks: usize,
    pub over_50ms_pct: f64,
    pub avg_phases_ms: TickPhasesMs,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TickPhasesMs {
    pub pre_tick: f64,
    pub inbound_packets: f64,
    pub active_chunks: f64,
    pub env_and_raids: f64,
    pub chunks_tick: f64,
    pub players: f64,
    pub entities_plan: f64,
    pub entities_tick: f64,
    pub entity_tracker: f64,
    pub block_entities: f64,
    pub tail_flush: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticFinding {
    pub severity: String,
    pub subsystem: String,
    pub title: String,
    pub evidence: String,
    pub recommendation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadTrace {
    pub thread_id: u64,
    pub thread_name: String,
    pub events: Vec<TraceEvent>,
}

/// Complete profiler snapshot produced by [`build_report`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileReport {
    pub label: String,
    pub wall_duration_ms: f64,
    pub total_cpu_span_ms: f64,
    pub process: ProcessDelta,
    pub alloc: AllocStatsSnapshot,
    pub alloc_rate_mb_per_sec: f64,
    pub allocs_per_sec: f64,
    pub tick_summary: TickSummary,
    pub ticks: Vec<TickSample>,
    pub categories: Vec<CategoryStat>,
    pub flat_spans: Vec<FlatSpanStat>,
    pub labeled_groups: FxHashMap<String, Vec<FlatSpanStat>>,
    pub call_tree: Vec<CallTreeNode>,
    pub threads: Vec<ThreadStat>,
    pub counters: Vec<CounterStat>,
    pub diagnostics: Vec<DiagnosticFinding>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub traces: Vec<ThreadTrace>,
}

/// Side-by-side comparison of two [`ProfileReport`]s (baseline vs candidate).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileDiff {
    pub baseline_label: String,
    pub candidate_label: String,
    pub mspt_before: f64,
    pub mspt_after: f64,
    pub mspt_speedup: f64,
    pub alloc_bytes_before: u64,
    pub alloc_bytes_after: u64,
    pub span_deltas: Vec<SpanDiffRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanDiffRow {
    pub name: String,
    pub self_ms_before: f64,
    pub self_ms_after: f64,
    pub speedup: f64,
    pub alloc_bytes_before: u64,
    pub alloc_bytes_after: u64,
}

struct MergedNode {
    span: SpanId,
    label: Option<&'static str>,
    calls: u64,
    total_ns: u64,
    self_ns: u64,
    total_allocs: u64,
    self_allocs: u64,
    total_alloc_bytes: u64,
    self_alloc_bytes: u64,
    min_ns: u64,
    max_ns: u64,
    histogram: LatencyHistogram,
    children: FxHashMap<ChildKey, usize>,
}

impl MergedNode {
    fn new(span: SpanId, label: Option<&'static str>) -> Self {
        Self {
            span,
            label,
            calls: 0,
            total_ns: 0,
            self_ns: 0,
            total_allocs: 0,
            self_allocs: 0,
            total_alloc_bytes: 0,
            self_alloc_bytes: 0,
            min_ns: u64::MAX,
            max_ns: 0,
            histogram: LatencyHistogram::new(),
            children: FxHashMap::default(),
        }
    }

    fn merge_call_node(&mut self, node: &CallNode) {
        self.calls = self.calls.saturating_add(node.calls);
        self.total_ns = self.total_ns.saturating_add(node.total_ns);
        self.self_ns = self.self_ns.saturating_add(node.self_ns);
        self.total_allocs = self.total_allocs.saturating_add(node.total_allocs);
        self.self_allocs = self.self_allocs.saturating_add(node.self_allocs);
        self.total_alloc_bytes = self
            .total_alloc_bytes
            .saturating_add(node.total_alloc_bytes);
        self.self_alloc_bytes = self.self_alloc_bytes.saturating_add(node.self_alloc_bytes);
        if node.min_ns < self.min_ns {
            self.min_ns = node.min_ns;
        }
        if node.max_ns > self.max_ns {
            self.max_ns = node.max_ns;
        }
        self.histogram.merge_from(&node.histogram);
    }
}

fn merge_src_tree(
    pool: &mut Vec<MergedNode>,
    dst_roots: &mut FxHashMap<ChildKey, usize>,
    src_nodes: &[CallNode],
    src_roots: &FxHashMap<ChildKey, u32>,
) {
    fn recurse(pool: &mut Vec<MergedNode>, dst_idx: usize, src_nodes: &[CallNode], src_idx: u32) {
        let src = &src_nodes[src_idx as usize];
        pool[dst_idx].merge_call_node(src);
        for (&child_key, &src_child_idx) in &src.children {
            let dst_child_idx = if let Some(&existing) = pool[dst_idx].children.get(&child_key) {
                existing
            } else {
                let idx = pool.len();
                pool.push(MergedNode::new(child_key.span, child_key.label));
                pool[dst_idx].children.insert(child_key, idx);
                idx
            };
            recurse(pool, dst_child_idx, src_nodes, src_child_idx);
        }
    }

    for (&root_key, &src_root_idx) in src_roots {
        let dst_root_idx = if let Some(&existing) = dst_roots.get(&root_key) {
            existing
        } else {
            let idx = pool.len();
            pool.push(MergedNode::new(root_key.span, root_key.label));
            dst_roots.insert(root_key, idx);
            idx
        };
        recurse(pool, dst_root_idx, src_nodes, src_root_idx);
    }
}

fn format_display_name(span: SpanId, label: Option<&str>) -> String {
    label.map_or_else(
        || span.name().to_string(),
        |lbl| format!("{}[{lbl}]", span.name()),
    )
}

struct FlatAcc {
    span: SpanId,
    label: Option<&'static str>,
    calls: u64,
    total_ns: u64,
    self_ns: u64,
    total_allocs: u64,
    self_allocs: u64,
    total_alloc_bytes: u64,
    self_alloc_bytes: u64,
    min_ns: u64,
    max_ns: u64,
    histogram: LatencyHistogram,
}

fn build_tree_nodes(
    pool: &[MergedNode],
    indices: impl IntoIterator<Item = usize>,
    next_id: &mut u32,
) -> Vec<CallTreeNode> {
    let mut out = Vec::new();
    for idx in indices {
        let node = &pool[idx];
        if node.calls == 0 && node.children.is_empty() {
            continue;
        }
        let id = *next_id;
        *next_id = next_id.wrapping_add(1);
        let child_indices: Vec<usize> = node.children.values().copied().collect();
        let mut children = build_tree_nodes(pool, child_indices, next_id);
        children.sort_by_key(|a| std::cmp::Reverse(a.total_ns));
        out.push(CallTreeNode {
            id,
            span: node.span.name().to_string(),
            label: node.label.map(ToOwned::to_owned),
            display_name: format_display_name(node.span, node.label),
            category: node.span.category().as_str().to_string(),
            color: node.span.category().color_hex().to_string(),
            calls: node.calls,
            total_ns: node.total_ns,
            self_ns: node.self_ns,
            total_allocs: node.total_allocs,
            self_allocs: node.self_allocs,
            total_alloc_bytes: node.total_alloc_bytes,
            self_alloc_bytes: node.self_alloc_bytes,
            min_ns: if node.min_ns == u64::MAX {
                0
            } else {
                node.min_ns
            },
            max_ns: node.max_ns,
            percentiles: node.histogram.percentiles(),
            children,
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.total_ns));
    out
}

/// Builds a complete [`ProfileReport`] from the current (or recently stopped) session.
#[expect(clippy::too_many_lines)]
#[must_use]
pub fn build_report(include_traces: bool) -> ProfileReport {
    let _suppress = SuppressAllocGuard::enter();
    flush_current_thread();

    let current_epoch = SESSION_EPOCH.load(Ordering::Acquire);
    let end_process = ProcessMetrics::capture();
    let alloc = snapshot_global_alloc_stats();

    let (label, wall_ms, process) = {
        let session = GLOBAL_REGISTRY
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wall_ms = session.started_at.elapsed().as_secs_f64() * 1000.0;
        let process = session.start_process.delta_to(&end_process, wall_ms);
        (session.label.clone(), wall_ms, process)
    };
    let wall_secs = (wall_ms / 1000.0).max(1e-9);

    let mut merged_pool: Vec<MergedNode> = Vec::new();
    let mut merged_roots: FxHashMap<ChildKey, usize> = FxHashMap::default();
    let mut total_counters = [0u64; CounterId::COUNT];
    let mut threads_out = Vec::new();
    let mut traces_out = Vec::new();

    {
        let threads = GLOBAL_REGISTRY
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in threads.iter() {
            let guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.epoch != current_epoch {
                continue;
            }
            if guard.nodes.is_empty()
                && guard.trace_events.is_empty()
                && guard.counters.iter().all(|&c| c == 0)
            {
                continue;
            }
            merge_src_tree(
                &mut merged_pool,
                &mut merged_roots,
                &guard.nodes,
                &guard.root_children,
            );
            for (dst, &src) in total_counters.iter_mut().zip(guard.counters.iter()) {
                *dst = dst.saturating_add(src);
            }

            // Per-thread top self-time spans
            let mut thread_flat: FxHashMap<&'static str, u64> = FxHashMap::default();
            for node in &guard.nodes {
                if node.self_ns > 0 {
                    *thread_flat.entry(node.span.name()).or_insert(0) += node.self_ns;
                }
            }
            let mut top_spans: Vec<(String, u64)> = thread_flat
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            top_spans.sort_by_key(|a| std::cmp::Reverse(a.1));
            top_spans.truncate(5);

            let active_pct = if wall_ms > 0.0 {
                (guard.root_total_ns as f64 / 1_000_000.0) / wall_ms * 100.0
            } else {
                0.0
            };

            threads_out.push(ThreadStat {
                thread_id: guard.thread_id,
                thread_name: guard.thread_name.clone(),
                active_ns: guard.root_total_ns,
                active_pct_of_wall: active_pct,
                total_allocs: guard.root_total_allocs,
                total_alloc_bytes: guard.root_total_alloc_bytes,
                top_spans,
            });

            if include_traces && !guard.trace_events.is_empty() {
                traces_out.push(ThreadTrace {
                    thread_id: guard.thread_id,
                    thread_name: guard.thread_name.clone(),
                    events: guard.trace_events.clone(),
                });
            }
        }
    }

    threads_out.sort_by_key(|a| std::cmp::Reverse(a.active_ns));

    // Aggregate flat spans & categories from merged call tree.
    let mut flat_map: FxHashMap<ChildKey, FlatAcc> = FxHashMap::default();
    let mut cat_map: FxHashMap<Category, (u64, u64, u64, u64)> = FxHashMap::default();
    let mut total_self_ns: u64 = 0;

    for node in &merged_pool {
        if node.calls == 0 {
            continue;
        }
        total_self_ns = total_self_ns.saturating_add(node.self_ns);
        let cat_entry = cat_map.entry(node.span.category()).or_insert((0, 0, 0, 0));
        cat_entry.0 = cat_entry.0.saturating_add(node.self_ns);
        cat_entry.1 = cat_entry.1.saturating_add(node.self_allocs);
        cat_entry.2 = cat_entry.2.saturating_add(node.self_alloc_bytes);
        cat_entry.3 = cat_entry.3.saturating_add(node.calls);

        let key = ChildKey {
            span: node.span,
            label: node.label,
        };
        let acc = flat_map.entry(key).or_insert_with(|| FlatAcc {
            span: node.span,
            label: node.label,
            calls: 0,
            total_ns: 0,
            self_ns: 0,
            total_allocs: 0,
            self_allocs: 0,
            total_alloc_bytes: 0,
            self_alloc_bytes: 0,
            min_ns: u64::MAX,
            max_ns: 0,
            histogram: LatencyHistogram::new(),
        });
        acc.calls = acc.calls.saturating_add(node.calls);
        acc.total_ns = acc.total_ns.saturating_add(node.total_ns);
        acc.self_ns = acc.self_ns.saturating_add(node.self_ns);
        acc.total_allocs = acc.total_allocs.saturating_add(node.total_allocs);
        acc.self_allocs = acc.self_allocs.saturating_add(node.self_allocs);
        acc.total_alloc_bytes = acc.total_alloc_bytes.saturating_add(node.total_alloc_bytes);
        acc.self_alloc_bytes = acc.self_alloc_bytes.saturating_add(node.self_alloc_bytes);
        if node.min_ns < acc.min_ns {
            acc.min_ns = node.min_ns;
        }
        if node.max_ns > acc.max_ns {
            acc.max_ns = node.max_ns;
        }
        acc.histogram.merge_from(&node.histogram);
    }

    let denom_self = (total_self_ns as f64).max(1.0);
    let mut flat_spans: Vec<FlatSpanStat> = flat_map
        .into_values()
        .map(|acc| {
            let calls_f = (acc.calls as f64).max(1.0);
            FlatSpanStat {
                name: format_display_name(acc.span, acc.label),
                span: acc.span.name().to_string(),
                label: acc.label.map(ToOwned::to_owned),
                category: acc.span.category().as_str().to_string(),
                color: acc.span.category().color_hex().to_string(),
                calls: acc.calls,
                total_ns: acc.total_ns,
                self_ns: acc.self_ns,
                self_pct: (acc.self_ns as f64 / denom_self) * 100.0,
                avg_ns: acc.total_ns as f64 / calls_f,
                min_ns: if acc.min_ns == u64::MAX {
                    0
                } else {
                    acc.min_ns
                },
                max_ns: acc.max_ns,
                percentiles: acc.histogram.percentiles(),
                total_allocs: acc.total_allocs,
                self_allocs: acc.self_allocs,
                total_alloc_bytes: acc.total_alloc_bytes,
                self_alloc_bytes: acc.self_alloc_bytes,
                alloc_bytes_per_call: acc.total_alloc_bytes as f64 / calls_f,
            }
        })
        .collect();
    flat_spans.sort_by_key(|a| std::cmp::Reverse(a.self_ns));

    let mut labeled_groups: FxHashMap<String, Vec<FlatSpanStat>> = FxHashMap::default();
    for stat in &flat_spans {
        if stat.label.is_some() {
            labeled_groups
                .entry(stat.span.clone())
                .or_default()
                .push(stat.clone());
        }
    }
    for group in labeled_groups.values_mut() {
        group.sort_by_key(|a| std::cmp::Reverse(a.total_ns));
    }

    let mut categories: Vec<CategoryStat> = cat_map
        .into_iter()
        .map(
            |(cat, (self_ns, self_allocs, self_alloc_bytes, calls))| CategoryStat {
                category: cat.as_str().to_string(),
                color: cat.color_hex().to_string(),
                self_ns,
                self_pct: (self_ns as f64 / denom_self) * 100.0,
                self_allocs,
                self_alloc_bytes,
                calls,
            },
        )
        .collect();
    categories.sort_by_key(|a| std::cmp::Reverse(a.self_ns));

    let mut next_id = 1u32;
    let call_tree = build_tree_nodes(&merged_pool, merged_roots.values().copied(), &mut next_id);

    let ticks: Vec<TickSample> = GLOBAL_REGISTRY
        .ticks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .cloned()
        .collect();
    let tick_summary = summarize_ticks(&ticks);
    let tick_divisor = (tick_summary.tick_count as f64).max(1.0);

    let counters: Vec<CounterStat> = CounterId::ALL
        .iter()
        .filter_map(|&cid| {
            let value = total_counters[cid.index()];
            (value > 0).then(|| CounterStat {
                name: cid.name().to_string(),
                value,
                per_second: value as f64 / wall_secs,
                per_tick: value as f64 / tick_divisor,
                unit: cid.unit().to_string(),
                description: cid.description().to_string(),
            })
        })
        .collect();

    let alloc_rate_mb_per_sec = (alloc.alloc_bytes as f64 / (1024.0 * 1024.0)) / wall_secs;
    let allocs_per_sec = alloc.alloc_count as f64 / wall_secs;

    let diagnostics = generate_diagnostics(
        &process,
        &alloc,
        alloc_rate_mb_per_sec,
        &tick_summary,
        &total_counters,
        &flat_spans,
    );

    ProfileReport {
        label,
        wall_duration_ms: wall_ms,
        total_cpu_span_ms: total_self_ns as f64 / 1_000_000.0,
        process,
        alloc,
        alloc_rate_mb_per_sec,
        allocs_per_sec,
        tick_summary,
        ticks,
        categories,
        flat_spans,
        labeled_groups,
        call_tree,
        threads: threads_out,
        counters,
        diagnostics,
        traces: traces_out,
    }
}

fn summarize_ticks(ticks: &[TickSample]) -> TickSummary {
    if ticks.is_empty() {
        return TickSummary::default();
    }
    let mut ms_vals: Vec<f64> = ticks
        .iter()
        .map(|t| t.total_ns as f64 / 1_000_000.0)
        .collect();
    ms_vals.sort_by(f64::total_cmp);
    let n = ms_vals.len();
    let sum: f64 = ms_vals.iter().sum();
    let avg = sum / n as f64;
    let pct = |q: f64| -> f64 {
        let idx = (((n - 1) as f64) * q).round() as usize;
        ms_vals[idx.min(n - 1)]
    };
    let over_50 = ms_vals.iter().filter(|&&v| v > 50.0).count();

    let mut psum = TickPhasesNs::default();
    for t in ticks {
        psum.pre_tick_ns = psum.pre_tick_ns.saturating_add(t.phases.pre_tick_ns);
        psum.inbound_packets_ns = psum
            .inbound_packets_ns
            .saturating_add(t.phases.inbound_packets_ns);
        psum.active_chunks_ns = psum
            .active_chunks_ns
            .saturating_add(t.phases.active_chunks_ns);
        psum.env_and_raids_ns = psum
            .env_and_raids_ns
            .saturating_add(t.phases.env_and_raids_ns);
        psum.chunks_tick_ns = psum.chunks_tick_ns.saturating_add(t.phases.chunks_tick_ns);
        psum.players_ns = psum.players_ns.saturating_add(t.phases.players_ns);
        psum.entities_plan_ns = psum
            .entities_plan_ns
            .saturating_add(t.phases.entities_plan_ns);
        psum.entities_tick_ns = psum
            .entities_tick_ns
            .saturating_add(t.phases.entities_tick_ns);
        psum.entity_tracker_ns = psum
            .entity_tracker_ns
            .saturating_add(t.phases.entity_tracker_ns);
        psum.block_entities_ns = psum
            .block_entities_ns
            .saturating_add(t.phases.block_entities_ns);
        psum.tail_flush_ns = psum.tail_flush_ns.saturating_add(t.phases.tail_flush_ns);
    }
    let nf = n as f64 * 1_000_000.0;

    TickSummary {
        tick_count: n,
        avg_mspt: avg,
        min_mspt: ms_vals[0],
        p50_mspt: pct(0.50),
        p95_mspt: pct(0.95),
        p99_mspt: pct(0.99),
        max_mspt: ms_vals[n - 1],
        effective_tps: if avg > 0.0 {
            (1000.0 / avg).min(20.0)
        } else {
            20.0
        },
        over_50ms_ticks: over_50,
        over_50ms_pct: (over_50 as f64 / n as f64) * 100.0,
        avg_phases_ms: TickPhasesMs {
            pre_tick: psum.pre_tick_ns as f64 / nf,
            inbound_packets: psum.inbound_packets_ns as f64 / nf,
            active_chunks: psum.active_chunks_ns as f64 / nf,
            env_and_raids: psum.env_and_raids_ns as f64 / nf,
            chunks_tick: psum.chunks_tick_ns as f64 / nf,
            players: psum.players_ns as f64 / nf,
            entities_plan: psum.entities_plan_ns as f64 / nf,
            entities_tick: psum.entities_tick_ns as f64 / nf,
            entity_tracker: psum.entity_tracker_ns as f64 / nf,
            block_entities: psum.block_entities_ns as f64 / nf,
            tail_flush: psum.tail_flush_ns as f64 / nf,
        },
    }
}

#[expect(clippy::too_many_lines)]
fn generate_diagnostics(
    process: &ProcessDelta,
    alloc: &AllocStatsSnapshot,
    alloc_rate_mb_s: f64,
    ticks: &TickSummary,
    counters: &[u64; CounterId::COUNT],
    flat_spans: &[FlatSpanStat],
) -> Vec<DiagnosticFinding> {
    let mut out = Vec::new();
    let cnt = |id: CounterId| counters[id.index()];

    if process.thread_count > (process.logical_cpus as u64).saturating_mul(2) {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "Threading".to_string(),
            title: "Severe thread pool oversubscription".to_string(),
            evidence: format!(
                "{} live OS threads on {} logical CPUs ({} involuntary ctx switches)",
                process.thread_count, process.logical_cpus, process.involuntary_ctxt_switches
            ),
            recommendation:
                "Consolidate global Rayon, simulation_pool, compute_pool, and per-dimension ChunkGen pools into 2-3 core-pinned pools."
                    .to_string(),
        });
    }

    if alloc.tracking_installed && alloc_rate_mb_s > 100.0 {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "Allocator".to_string(),
            title: "Heavy heap allocation churn".to_string(),
            evidence: format!(
                "{:.1} MB/s allocated ({} total allocs, {:.1} MB total)",
                alloc_rate_mb_s,
                alloc.alloc_count,
                alloc.alloc_bytes as f64 / (1024.0 * 1024.0)
            ),
            recommendation:
                "Pool hot scratch buffers (DensityBuffer, SpawnState, collision Vecs) and migrate hot paths to SoA/ECS + zero-copy wire buffers."
                    .to_string(),
        });
    }

    let conservative = cnt(CounterId::IslandsConservativeEntities);
    let audited = cnt(CounterId::IslandsAuditedEntities);
    if conservative > audited && conservative > 0 {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "EntityIslands".to_string(),
            title: "Entity Islands dominated by unaudited conservative bounds".to_string(),
            evidence: format!(
                "{conservative} conservative vs {audited} audited reports; {} serial fallbacks vs {} parallel ticks",
                cnt(CounterId::IslandsSerialFallbackTicks),
                cnt(CounterId::IslandsParallelTicks)
            ),
            recommendation:
                "Replace dynamic per-tick EntityIslands with Folia-style static region ownership or audit all common mobs."
                    .to_string(),
        });
    }

    let nav_inval = cnt(CounterId::BlockNavInvalidations);
    if nav_inval > 10_000 {
        out.push(DiagnosticFinding {
            severity: "CRITICAL".to_string(),
            subsystem: "BlockUpdates".to_string(),
            title: "O(Blocks * Entities) mob navigation invalidation storm".to_string(),
            evidence: format!(
                "{nav_inval} mob visits from {} block state mutations",
                cnt(CounterId::BlockStateSets)
            ),
            recommendation:
                "Replace linear entity scan in World::send_block_updated with per-chunk AtomicU64 version counter polled lazily by active navigators."
                    .to_string(),
        });
    }

    let swap_scans = cnt(CounterId::PaletteSwapRemoveRescan);
    if swap_scans > 100 {
        out.push(DiagnosticFinding {
            severity: "MEDIUM".to_string(),
            subsystem: "ChunkPalette".to_string(),
            title: "Frequent 4096-element subchunk rescans in BlockPalette::set".to_string(),
            evidence: format!("{swap_scans} swap_remove full-section rewrites + {} homo->hetero 8KiB transitions", cnt(CounterId::PaletteHomoToHetero)),
            recommendation:
                "Use lazy tombstone compaction (only compact at 256 entries or on serialization) and direct 2-state homo->hetero transition."
                    .to_string(),
        });
    }

    let light_fill = cnt(CounterId::LightSkyFullAllocFromFill);
    if light_fill > 0 {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "Lighting".to_string(),
            title: "LightContainer::fill() allocates 2KiB Full arrays for uniform sections".to_string(),
            evidence: format!(
                "{light_fill} sections allocated ({:.1} MiB wasted RAM & wire/disk payload)",
                (light_fill as f64 * 2048.0) / (1024.0 * 1024.0)
            ),
            recommendation:
                "Change LightContainer::fill(v) to set Self::Empty(v) instead of Self::new_filled(v)."
                    .to_string(),
        });
    }

    if let Some(path_span) = flat_spans
        .iter()
        .find(|s| s.span == SpanId::MobPathGetPathType.name() && s.calls > 100)
        && path_span.total_alloc_bytes / path_span.calls > 4096
    {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "MobAI".to_string(),
            title: "Heavy heap allocation per PathNavigation::get_path_type call".to_string(),
            evidence: format!(
                "{} calls ({:.1} MiB allocated, {:.0} B/call)",
                path_span.calls,
                path_span.total_alloc_bytes as f64 / (1024.0 * 1024.0),
                path_span.total_alloc_bytes as f64 / path_span.calls as f64
            ),
            recommendation:
                "Use a static [PathType; NUM_BLOCK_STATES] LUT and reuse a persistent PathTypeCache inside PathNavigation."
                    .to_string(),
        });
    }

    let wasted_bedrock = cnt(CounterId::BedrockWastedBlockPackets);
    if wasted_bedrock > 0 {
        out.push(DiagnosticFinding {
            severity: "MEDIUM".to_string(),
            subsystem: "Networking".to_string(),
            title: "Bedrock block update packets built with 0 Bedrock clients".to_string(),
            evidence: format!("{wasted_bedrock} unused Bedrock packets constructed in flush_block_updates"),
            recommendation:
                "Track bedrock_player_count: AtomicU32 on World and skip Bedrock packet construction when 0."
                    .to_string(),
        });
    }

    let chunk_hits = cnt(CounterId::EncodedChunkCacheHits);
    let chunk_misses = cnt(CounterId::EncodedChunkCacheMisses);
    if chunk_misses > 20 && chunk_hits < chunk_misses {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "ChunkNetworking".to_string(),
            title: "Low encoded_chunk_cache hit rate (cleared every tick)".to_string(),
            evidence: format!(
                "{chunk_hits} hits vs {chunk_misses} misses ({:.1}% hit rate)",
                chunk_hits as f64 / (chunk_hits + chunk_misses).max(1) as f64 * 100.0
            ),
            recommendation:
                "Replace tick-cleared cache with persistent dirty-epoch pre-compressed wire cache on ChunkData."
                    .to_string(),
        });
    }

    let index_rebuilds = cnt(CounterId::EntityIndexRebuilds);
    if index_rebuilds > 5 {
        out.push(DiagnosticFinding {
            severity: "HIGH".to_string(),
            subsystem: "EntityIndex".to_string(),
            title: "Repeated full O(N) EntityIndex rebuilds on ArcSwap mutations".to_string(),
            evidence: format!(
                "{index_rebuilds} full rebuilds + {} cell-crossing write-lock upgrades",
                cnt(CounterId::EntityIndexCellCrossings)
            ),
            recommendation:
                "Switch to an incremental chunk-section EntitySectionStorage + generational arena."
                    .to_string(),
        });
    }

    let translate_calls = cnt(CounterId::NetTranslateOutgoingCalls);
    if translate_calls > 10_000 {
        out.push(DiagnosticFinding {
            severity: "MEDIUM".to_string(),
            subsystem: "Networking".to_string(),
            title: "High per-packet translate_outgoing Arc + SipHash overhead".to_string(),
            evidence: format!("{translate_calls} per-recipient translate_outgoing checks"),
            recommendation:
                "Replace with a 1-ns AtomicU64 plugin event bitmask and pre-framed shared broadcast packets."
                    .to_string(),
        });
    }

    if ticks.over_50ms_ticks > 0 {
        out.push(DiagnosticFinding {
            severity: "CRITICAL".to_string(),
            subsystem: "TickLoop".to_string(),
            title: "Ticks exceeding 50ms (20 TPS budget)".to_string(),
            evidence: format!(
                "{}/{} ticks ({:.1}%) > 50ms | avg {:.2}ms, p95 {:.2}ms, max {:.2}ms",
                ticks.over_50ms_ticks,
                ticks.tick_count,
                ticks.over_50ms_pct,
                ticks.avg_mspt,
                ticks.p95_mspt,
                ticks.max_mspt
            ),
            recommendation: "Inspect the top self-time hotspots and spike ticks in the timeline."
                .to_string(),
        });
    }

    if let Some(top) = flat_spans.first()
        && top.self_pct > 25.0
    {
        out.push(DiagnosticFinding {
            severity: "INFO".to_string(),
            subsystem: top.category.clone(),
            title: format!("Dominant hotspot: {}", top.name),
            evidence: format!(
                "{:.1}% of total profiled CPU ({:.2} ms across {} calls, {:.1} B/call alloc)",
                top.self_pct,
                top.self_ns as f64 / 1_000_000.0,
                top.calls,
                top.alloc_bytes_per_call
            ),
            recommendation: "Prioritize optimizing or re-architecting this span first.".to_string(),
        });
    }

    out
}

/// Compares a baseline and candidate report to quantify regressions and speedups.
#[must_use]
pub fn diff_reports(baseline: &ProfileReport, candidate: &ProfileReport) -> ProfileDiff {
    let base_map: FxHashMap<&str, &FlatSpanStat> = baseline
        .flat_spans
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();
    let mut rows = Vec::new();
    for cand in &candidate.flat_spans {
        if let Some(base) = base_map.get(cand.name.as_str()) {
            let b_ms = base.self_ns as f64 / 1_000_000.0;
            let c_ms = cand.self_ns as f64 / 1_000_000.0;
            let speedup = if c_ms > 0.0 { b_ms / c_ms } else { 1.0 };
            rows.push(SpanDiffRow {
                name: cand.name.clone(),
                self_ms_before: b_ms,
                self_ms_after: c_ms,
                speedup,
                alloc_bytes_before: base.self_alloc_bytes,
                alloc_bytes_after: cand.self_alloc_bytes,
            });
        }
    }
    rows.sort_by(|a, b| {
        (b.self_ms_before - b.self_ms_after)
            .abs()
            .total_cmp(&(a.self_ms_before - a.self_ms_after).abs())
    });
    let mspt_speedup = if candidate.tick_summary.avg_mspt > 0.0 {
        baseline.tick_summary.avg_mspt / candidate.tick_summary.avg_mspt
    } else {
        1.0
    };
    ProfileDiff {
        baseline_label: baseline.label.clone(),
        candidate_label: candidate.label.clone(),
        mspt_before: baseline.tick_summary.avg_mspt,
        mspt_after: candidate.tick_summary.avg_mspt,
        mspt_speedup,
        alloc_bytes_before: baseline.alloc.alloc_bytes,
        alloc_bytes_after: candidate.alloc.alloc_bytes,
        span_deltas: rows,
    }
}
