use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::alloc_tracker::{
    SuppressAllocGuard, flush_thread_alloc_deltas, reset_global_alloc_stats, set_alloc_tracking,
    thread_alloc_counters,
};
use crate::histogram::LatencyHistogram;
use crate::spans::{CounterId, SpanId};
use crate::system_info::ProcessMetrics;

pub(crate) static PROFILER_ENABLED: AtomicBool = AtomicBool::new(false);
pub(crate) static TRACE_EVENTS_ENABLED: AtomicBool = AtomicBool::new(false);
pub(crate) static SESSION_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEXT_THREAD_ID: AtomicU64 = AtomicU64::new(1);
static MAX_TRACE_EVENTS_PER_THREAD: AtomicU64 = AtomicU64::new(50_000);
static MAX_TICK_HISTORY: AtomicU64 = AtomicU64::new(1_200);

/// Periodic flush threshold inside deeply nested or long-running spans.
const FLUSH_EVERY_N_SPANS: u32 = 4096;

/// Session start configuration.
#[derive(Debug, Clone)]
pub struct ProfileConfig {
    pub label: String,
    pub track_allocations: bool,
    pub record_trace_events: bool,
    pub max_trace_events_per_thread: usize,
    pub max_tick_history: usize,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            label: "session".to_string(),
            track_allocations: true,
            record_trace_events: true,
            max_trace_events_per_thread: 40_000,
            max_tick_history: 1_200,
        }
    }
}

/// Phase timings captured for a single server/world tick.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TickPhasesNs {
    pub pre_tick_ns: u64,
    pub inbound_packets_ns: u64,
    pub active_chunks_ns: u64,
    pub env_and_raids_ns: u64,
    pub chunks_tick_ns: u64,
    pub players_ns: u64,
    pub entities_plan_ns: u64,
    pub entities_tick_ns: u64,
    pub entity_tracker_ns: u64,
    pub block_entities_ns: u64,
    pub tail_flush_ns: u64,
}

/// Per-tick telemetry sample stored in the global tick ring buffer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TickSample {
    pub tick_number: i32,
    pub ts_offset_ns: u64,
    pub total_ns: u64,
    pub phases: TickPhasesNs,
    pub entities: u32,
    pub players: u32,
    pub active_chunks: u32,
    pub block_entities: u32,
    pub alloc_count: u64,
    pub alloc_bytes: u64,
}

/// Timestamped span event used for Perfetto / Chrome Trace export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    pub ts_ns: u64,
    pub dur_ns: u64,
    pub span: SpanId,
    pub label: Option<String>,
    pub alloc_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ChildKey {
    pub span: SpanId,
    pub label: Option<&'static str>,
}

/// A single node inside a thread's hierarchical call tree.
#[derive(Debug, Clone)]
pub(crate) struct CallNode {
    pub span: SpanId,
    pub calls: u64,
    pub total_ns: u64,
    pub self_ns: u64,
    pub total_allocs: u64,
    pub self_allocs: u64,
    pub total_alloc_bytes: u64,
    pub self_alloc_bytes: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    pub histogram: LatencyHistogram,
    pub children: FxHashMap<ChildKey, u32>,
}

impl CallNode {
    fn new(span: SpanId) -> Self {
        Self {
            span,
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

    fn merge_stats_from(&mut self, other: &Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.total_ns = self.total_ns.saturating_add(other.total_ns);
        self.self_ns = self.self_ns.saturating_add(other.self_ns);
        self.total_allocs = self.total_allocs.saturating_add(other.total_allocs);
        self.self_allocs = self.self_allocs.saturating_add(other.self_allocs);
        self.total_alloc_bytes = self
            .total_alloc_bytes
            .saturating_add(other.total_alloc_bytes);
        self.self_alloc_bytes = self.self_alloc_bytes.saturating_add(other.self_alloc_bytes);
        if other.min_ns < self.min_ns {
            self.min_ns = other.min_ns;
        }
        if other.max_ns > self.max_ns {
            self.max_ns = other.max_ns;
        }
        self.histogram.merge_from(&other.histogram);
    }

    fn clear_stats(&mut self) {
        self.calls = 0;
        self.total_ns = 0;
        self.self_ns = 0;
        self.total_allocs = 0;
        self.self_allocs = 0;
        self.total_alloc_bytes = 0;
        self.self_alloc_bytes = 0;
        self.min_ns = u64::MAX;
        self.max_ns = 0;
        self.histogram.clear();
    }
}

/// Published thread state readable by [`crate::snapshot`] and [`crate::stop`].
pub(crate) struct ThreadPublished {
    pub epoch: u64,
    pub thread_id: u64,
    pub thread_name: String,
    pub nodes: Vec<CallNode>,
    pub root_children: FxHashMap<ChildKey, u32>,
    pub counters: Box<[u64; CounterId::COUNT]>,
    pub root_total_ns: u64,
    pub root_total_allocs: u64,
    pub root_total_alloc_bytes: u64,
    pub trace_events: Vec<TraceEvent>,
}

impl ThreadPublished {
    fn new(epoch: u64, thread_id: u64, thread_name: String) -> Self {
        Self {
            epoch,
            thread_id,
            thread_name,
            nodes: Vec::new(),
            root_children: FxHashMap::default(),
            counters: Box::new([0; CounterId::COUNT]),
            root_total_ns: 0,
            root_total_allocs: 0,
            root_total_alloc_bytes: 0,
            trace_events: Vec::new(),
        }
    }

    fn reset_for_epoch(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.nodes.clear();
        self.root_children.clear();
        self.counters.fill(0);
        self.root_total_ns = 0;
        self.root_total_allocs = 0;
        self.root_total_alloc_bytes = 0;
        self.trace_events.clear();
    }

    fn merge_tree_from(&mut self, src_nodes: &[CallNode], src_roots: &FxHashMap<ChildKey, u32>) {
        // Recursive DFS copy/merge of call tree nodes.
        fn merge_subtree(
            dst_nodes: &mut Vec<CallNode>,
            dst_parent: u32,
            dst_map_key: ChildKey,
            src_nodes: &[CallNode],
            src_idx: u32,
            dst_idx: u32,
        ) {
            let src = &src_nodes[src_idx as usize];
            if src.calls > 0 {
                dst_nodes[dst_idx as usize].merge_stats_from(src);
            }
            let _ = (dst_parent, dst_map_key);
            for (&child_key, &src_child_idx) in &src.children {
                let dst_child_idx =
                    if let Some(&existing) = dst_nodes[dst_idx as usize].children.get(&child_key) {
                        existing
                    } else {
                        let new_idx = dst_nodes.len() as u32;
                        dst_nodes.push(CallNode::new(child_key.span));
                        dst_nodes[dst_idx as usize]
                            .children
                            .insert(child_key, new_idx);
                        new_idx
                    };
                merge_subtree(
                    dst_nodes,
                    dst_idx,
                    child_key,
                    src_nodes,
                    src_child_idx,
                    dst_child_idx,
                );
            }
        }

        for (&root_key, &src_root_idx) in src_roots {
            let dst_root_idx = if let Some(&existing) = self.root_children.get(&root_key) {
                existing
            } else {
                let new_idx = self.nodes.len() as u32;
                self.nodes.push(CallNode::new(root_key.span));
                self.root_children.insert(root_key, new_idx);
                new_idx
            };
            merge_subtree(
                &mut self.nodes,
                u32::MAX,
                root_key,
                src_nodes,
                src_root_idx,
                dst_root_idx,
            );
        }
    }
}

struct ActiveFrame {
    node_idx: u32,
    span: SpanId,
    label: Option<&'static str>,
    start: Instant,
    start_allocs: u64,
    start_alloc_bytes: u64,
    children_ns: u64,
    children_allocs: u64,
    children_alloc_bytes: u64,
}

/// Thread-local zero-lock recorder flushed on root exit or every `FLUSH_EVERY_N_SPANS`.
struct ThreadLocalRecorder {
    epoch: u64,
    published: Arc<Mutex<ThreadPublished>>,
    stack: Vec<ActiveFrame>,
    nodes: Vec<CallNode>,
    root_children: FxHashMap<ChildKey, u32>,
    counters: Box<[u64; CounterId::COUNT]>,
    root_total_ns: u64,
    root_total_allocs: u64,
    root_total_alloc_bytes: u64,
    trace_events: Vec<TraceEvent>,
    spans_since_flush: u32,
    dirty_counters: bool,
}

impl ThreadLocalRecorder {
    fn new() -> Self {
        let _suppress = SuppressAllocGuard::enter();
        let thread_id = NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed);
        let thread_name = std::thread::current()
            .name()
            .map_or_else(|| format!("thread-{thread_id}"), ToOwned::to_owned);
        let epoch = SESSION_EPOCH.load(Ordering::Acquire);
        let published = Arc::new(Mutex::new(ThreadPublished::new(
            epoch,
            thread_id,
            thread_name,
        )));
        GLOBAL_REGISTRY.register_thread(Arc::clone(&published));
        Self {
            epoch,
            published,
            stack: Vec::with_capacity(32),
            nodes: Vec::with_capacity(64),
            root_children: FxHashMap::default(),
            counters: Box::new([0; CounterId::COUNT]),
            root_total_ns: 0,
            root_total_allocs: 0,
            root_total_alloc_bytes: 0,
            trace_events: Vec::new(),
            spans_since_flush: 0,
            dirty_counters: false,
        }
    }

    fn sync_epoch(&mut self) {
        let current = SESSION_EPOCH.load(Ordering::Acquire);
        if self.epoch != current {
            let _suppress = SuppressAllocGuard::enter();
            self.epoch = current;
            self.stack.clear();
            self.nodes.clear();
            self.root_children.clear();
            self.counters.fill(0);
            self.root_total_ns = 0;
            self.root_total_allocs = 0;
            self.root_total_alloc_bytes = 0;
            self.trace_events.clear();
            self.spans_since_flush = 0;
            self.dirty_counters = false;
        }
    }

    fn enter(&mut self, span: SpanId, label: Option<&'static str>) -> bool {
        let _suppress = SuppressAllocGuard::enter();
        if self.stack.is_empty() {
            self.sync_epoch();
        }
        let key = ChildKey { span, label };
        let node_idx = if let Some(parent) = self.stack.last() {
            let parent_idx = parent.node_idx;
            if let Some(&existing) = self.nodes[parent_idx as usize].children.get(&key) {
                existing
            } else {
                let new_idx = self.nodes.len() as u32;
                self.nodes.push(CallNode::new(span));
                self.nodes[parent_idx as usize]
                    .children
                    .insert(key, new_idx);
                new_idx
            }
        } else if let Some(&existing) = self.root_children.get(&key) {
            existing
        } else {
            let new_idx = self.nodes.len() as u32;
            self.nodes.push(CallNode::new(span));
            self.root_children.insert(key, new_idx);
            new_idx
        };

        let (start_allocs, start_alloc_bytes) = thread_alloc_counters();
        self.stack.push(ActiveFrame {
            node_idx,
            span,
            label,
            start: Instant::now(),
            start_allocs,
            start_alloc_bytes,
            children_ns: 0,
            children_allocs: 0,
            children_alloc_bytes: 0,
        });
        true
    }

    fn exit(&mut self) {
        let end = Instant::now();
        let (end_allocs, end_alloc_bytes) = thread_alloc_counters();
        let _suppress = SuppressAllocGuard::enter();
        let Some(frame) = self.stack.pop() else {
            return;
        };
        let dur_ns = end.saturating_duration_since(frame.start).as_nanos() as u64;
        let total_allocs = end_allocs.wrapping_sub(frame.start_allocs);
        let total_alloc_bytes = end_alloc_bytes.wrapping_sub(frame.start_alloc_bytes);

        let self_ns = dur_ns.saturating_sub(frame.children_ns);
        let self_allocs = total_allocs.saturating_sub(frame.children_allocs);
        let self_alloc_bytes = total_alloc_bytes.saturating_sub(frame.children_alloc_bytes);

        if let Some(node) = self.nodes.get_mut(frame.node_idx as usize) {
            node.calls = node.calls.saturating_add(1);
            node.total_ns = node.total_ns.saturating_add(dur_ns);
            node.self_ns = node.self_ns.saturating_add(self_ns);
            node.total_allocs = node.total_allocs.saturating_add(total_allocs);
            node.self_allocs = node.self_allocs.saturating_add(self_allocs);
            node.total_alloc_bytes = node.total_alloc_bytes.saturating_add(total_alloc_bytes);
            node.self_alloc_bytes = node.self_alloc_bytes.saturating_add(self_alloc_bytes);
            if dur_ns < node.min_ns {
                node.min_ns = dur_ns;
            }
            if dur_ns > node.max_ns {
                node.max_ns = dur_ns;
            }
            node.histogram.record(dur_ns);
        }

        if let Some(parent) = self.stack.last_mut() {
            parent.children_ns = parent.children_ns.saturating_add(dur_ns);
            parent.children_allocs = parent.children_allocs.saturating_add(total_allocs);
            parent.children_alloc_bytes = parent
                .children_alloc_bytes
                .saturating_add(total_alloc_bytes);
        } else {
            self.root_total_ns = self.root_total_ns.saturating_add(dur_ns);
            self.root_total_allocs = self.root_total_allocs.saturating_add(total_allocs);
            self.root_total_alloc_bytes = self
                .root_total_alloc_bytes
                .saturating_add(total_alloc_bytes);
        }

        if TRACE_EVENTS_ENABLED.load(Ordering::Relaxed) {
            let cap = MAX_TRACE_EVENTS_PER_THREAD.load(Ordering::Relaxed) as usize;
            if self.trace_events.len() < cap {
                let ts_ns = GLOBAL_REGISTRY.offset_ns(frame.start);
                self.trace_events.push(TraceEvent {
                    ts_ns,
                    dur_ns,
                    span: frame.span,
                    label: frame.label.map(ToOwned::to_owned),
                    alloc_bytes: total_alloc_bytes,
                });
            }
        }

        self.spans_since_flush = self.spans_since_flush.wrapping_add(1);
        if self.stack.is_empty() || self.spans_since_flush >= FLUSH_EVERY_N_SPANS {
            self.flush();
        }
    }

    fn add_counter(&mut self, counter: CounterId, delta: u64) {
        if self.stack.is_empty() {
            self.sync_epoch();
        }
        let slot = &mut self.counters[counter.index()];
        *slot = slot.saturating_add(delta);
        self.dirty_counters = true;
        self.spans_since_flush = self.spans_since_flush.wrapping_add(1);
        if self.stack.is_empty() && self.spans_since_flush >= 1024 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let _suppress = SuppressAllocGuard::enter();
        flush_thread_alloc_deltas();
        let current_epoch = SESSION_EPOCH.load(Ordering::Acquire);
        if self.epoch != current_epoch {
            return;
        }
        let mut guard = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.epoch != self.epoch {
            guard.reset_for_epoch(self.epoch);
        }
        if !self.nodes.is_empty() {
            guard.merge_tree_from(&self.nodes, &self.root_children);
            for node in &mut self.nodes {
                node.clear_stats();
            }
        }
        if self.dirty_counters {
            for (dst, src) in guard.counters.iter_mut().zip(self.counters.iter_mut()) {
                *dst = dst.saturating_add(*src);
                *src = 0;
            }
            self.dirty_counters = false;
        }
        guard.root_total_ns = guard.root_total_ns.saturating_add(self.root_total_ns);
        guard.root_total_allocs = guard
            .root_total_allocs
            .saturating_add(self.root_total_allocs);
        guard.root_total_alloc_bytes = guard
            .root_total_alloc_bytes
            .saturating_add(self.root_total_alloc_bytes);
        self.root_total_ns = 0;
        self.root_total_allocs = 0;
        self.root_total_alloc_bytes = 0;

        if !self.trace_events.is_empty() {
            let cap = MAX_TRACE_EVENTS_PER_THREAD.load(Ordering::Relaxed) as usize;
            let remaining = cap.saturating_sub(guard.trace_events.len());
            if remaining > 0 {
                let take = self.trace_events.len().min(remaining);
                guard.trace_events.extend(self.trace_events.drain(..take));
            }
            self.trace_events.clear();
        }
        self.spans_since_flush = 0;
    }
}

impl Drop for ThreadLocalRecorder {
    fn drop(&mut self) {
        self.flush();
    }
}

thread_local! {
    static TLS_RECORDER: RefCell<ThreadLocalRecorder> = RefCell::new(ThreadLocalRecorder::new());
}

pub(crate) struct SessionMeta {
    pub label: String,
    pub epoch: u64,
    pub started_at: Instant,
    pub start_process: ProcessMetrics,
}

pub(crate) struct ProfilerRegistry {
    pub threads: Mutex<Vec<Arc<Mutex<ThreadPublished>>>>,
    pub ticks: Mutex<VecDeque<TickSample>>,
    pub session: Mutex<SessionMeta>,
}

impl ProfilerRegistry {
    fn new() -> Self {
        Self {
            threads: Mutex::new(Vec::with_capacity(64)),
            ticks: Mutex::new(VecDeque::with_capacity(1200)),
            session: Mutex::new(SessionMeta {
                label: "idle".to_string(),
                epoch: 0,
                started_at: Instant::now(),
                start_process: ProcessMetrics::default(),
            }),
        }
    }

    fn register_thread(&self, slot: Arc<Mutex<ThreadPublished>>) {
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(slot);
    }

    pub(crate) fn offset_ns(&self, instant: Instant) -> u64 {
        let start = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .started_at;
        instant.saturating_duration_since(start).as_nanos() as u64
    }
}

pub(crate) static GLOBAL_REGISTRY: LazyLock<ProfilerRegistry> =
    LazyLock::new(ProfilerRegistry::new);

/// RAII span guard returned by [`enter_span`] and [`enter_labeled_span`].
pub struct SpanGuard {
    active: bool,
}

impl Drop for SpanGuard {
    #[inline]
    fn drop(&mut self) {
        if self.active {
            let _ = TLS_RECORDER.try_with(|rec| {
                if let Ok(mut guard) = rec.try_borrow_mut() {
                    guard.exit();
                }
            });
        }
    }
}

#[inline]
#[must_use]
pub fn is_enabled() -> bool {
    PROFILER_ENABLED.load(Ordering::Relaxed)
}

#[inline]
#[must_use]
pub fn is_trace_enabled() -> bool {
    TRACE_EVENTS_ENABLED.load(Ordering::Relaxed)
}

#[inline]
#[must_use]
pub fn enter_span(span: SpanId) -> SpanGuard {
    if !PROFILER_ENABLED.load(Ordering::Relaxed) {
        return SpanGuard { active: false };
    }
    let active = TLS_RECORDER
        .try_with(|rec| {
            rec.try_borrow_mut()
                .is_ok_and(|mut guard| guard.enter(span, None))
        })
        .unwrap_or(false);
    SpanGuard { active }
}

#[inline]
#[must_use]
pub fn enter_labeled_span(span: SpanId, label: &'static str) -> SpanGuard {
    if !PROFILER_ENABLED.load(Ordering::Relaxed) {
        return SpanGuard { active: false };
    }
    let active = TLS_RECORDER
        .try_with(|rec| {
            rec.try_borrow_mut()
                .is_ok_and(|mut guard| guard.enter(span, Some(label)))
        })
        .unwrap_or(false);
    SpanGuard { active }
}

#[inline]
pub fn add_counter(counter: CounterId, delta: u64) {
    if !PROFILER_ENABLED.load(Ordering::Relaxed) || delta == 0 {
        return;
    }
    let _ = TLS_RECORDER.try_with(|rec| {
        if let Ok(mut guard) = rec.try_borrow_mut() {
            guard.add_counter(counter, delta);
        }
    });
}

/// Flushes the calling thread's local profiler buffer into the shared registry.
pub fn flush_current_thread() {
    let _ = TLS_RECORDER.try_with(|rec| {
        if let Ok(mut guard) = rec.try_borrow_mut() {
            guard.flush();
        }
    });
}

/// Records a completed tick sample into the global ring buffer.
pub fn record_tick_sample(mut sample: TickSample) {
    if !PROFILER_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let _suppress = SuppressAllocGuard::enter();
    sample.ts_offset_ns = GLOBAL_REGISTRY.offset_ns(Instant::now());
    let max_len = MAX_TICK_HISTORY.load(Ordering::Relaxed) as usize;
    let mut ticks = GLOBAL_REGISTRY
        .ticks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if max_len > 0 {
        while ticks.len() >= max_len {
            ticks.pop_front();
        }
        ticks.push_back(sample);
    }
}

/// Starts a fresh profiling session, resetting all counters and thread buffers.
pub fn start_session(config: ProfileConfig) {
    let _suppress = SuppressAllocGuard::enter();
    PROFILER_ENABLED.store(false, Ordering::Release);
    TRACE_EVENTS_ENABLED.store(false, Ordering::Release);
    set_alloc_tracking(false);

    let new_epoch = SESSION_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    MAX_TRACE_EVENTS_PER_THREAD.store(config.max_trace_events_per_thread as u64, Ordering::Relaxed);
    MAX_TICK_HISTORY.store(config.max_tick_history as u64, Ordering::Relaxed);

    {
        let threads = GLOBAL_REGISTRY
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in threads.iter() {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reset_for_epoch(new_epoch);
        }
    }
    GLOBAL_REGISTRY
        .ticks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();

    reset_global_alloc_stats();
    let start_process = ProcessMetrics::capture();
    {
        let mut session = GLOBAL_REGISTRY
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        session.label = config.label;
        session.epoch = new_epoch;
        session.started_at = Instant::now();
        session.start_process = start_process;
        drop(session);
    };

    set_alloc_tracking(config.track_allocations);
    TRACE_EVENTS_ENABLED.store(config.record_trace_events, Ordering::Release);
    PROFILER_ENABLED.store(true, Ordering::Release);
}

/// Stops the active profiling session (leaving collected data available for snapshot/report).
pub fn stop_recording() {
    PROFILER_ENABLED.store(false, Ordering::Release);
    TRACE_EVENTS_ENABLED.store(false, Ordering::Release);
    set_alloc_tracking(false);
    flush_current_thread();
}
