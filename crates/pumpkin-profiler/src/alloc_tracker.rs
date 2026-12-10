use mimalloc::MiMalloc;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

/// Enables per-allocation accounting inside [`TrackingAllocator`].
static ALLOC_TRACKING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCATOR_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Global allocation counters updated in lock-free batches from thread-local accumulators
/// so multi-threaded workloads suffer near-zero cache-line contention during profiling.
static GLOBAL_ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static GLOBAL_ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static GLOBAL_DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static GLOBAL_DEALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static GLOBAL_REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static GLOBAL_LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
static GLOBAL_PEAK_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Flush TLS deltas into global atomics every N operations.
const BATCH_MASK: u64 = 255;

#[derive(Default)]
struct TlsAllocState {
    /// Monotonic counters read on span enter/exit (never reset mid-thread).
    monotonic_allocs: Cell<u64>,
    monotonic_alloc_bytes: Cell<u64>,
    /// Unflushed deltas pending batch push to globals.
    pending_allocs: Cell<u64>,
    pending_alloc_bytes: Cell<u64>,
    pending_deallocs: Cell<u64>,
    pending_dealloc_bytes: Cell<u64>,
    pending_reallocs: Cell<u64>,
    ops: Cell<u64>,
    suppress: Cell<u32>,
}

impl TlsAllocState {
    const fn new() -> Self {
        Self {
            monotonic_allocs: Cell::new(0),
            monotonic_alloc_bytes: Cell::new(0),
            pending_allocs: Cell::new(0),
            pending_alloc_bytes: Cell::new(0),
            pending_deallocs: Cell::new(0),
            pending_dealloc_bytes: Cell::new(0),
            pending_reallocs: Cell::new(0),
            ops: Cell::new(0),
            suppress: Cell::new(0),
        }
    }

    #[inline]
    fn maybe_flush(&self) {
        let next = self.ops.get().wrapping_add(1);
        self.ops.set(next);
        if (next & BATCH_MASK) == 0 {
            self.flush_to_global();
        }
    }

    #[inline(never)]
    fn flush_to_global(&self) {
        let allocs = self.pending_allocs.replace(0);
        let alloc_bytes = self.pending_alloc_bytes.replace(0);
        let deallocs = self.pending_deallocs.replace(0);
        let dealloc_bytes = self.pending_dealloc_bytes.replace(0);
        let reallocs = self.pending_reallocs.replace(0);

        if allocs != 0 {
            GLOBAL_ALLOC_COUNT.fetch_add(allocs, Ordering::Relaxed);
        }
        if alloc_bytes != 0 {
            GLOBAL_ALLOC_BYTES.fetch_add(alloc_bytes, Ordering::Relaxed);
        }
        if deallocs != 0 {
            GLOBAL_DEALLOC_COUNT.fetch_add(deallocs, Ordering::Relaxed);
        }
        if dealloc_bytes != 0 {
            GLOBAL_DEALLOC_BYTES.fetch_add(dealloc_bytes, Ordering::Relaxed);
        }
        if reallocs != 0 {
            GLOBAL_REALLOC_COUNT.fetch_add(reallocs, Ordering::Relaxed);
        }
        let delta = (alloc_bytes as i64).wrapping_sub(dealloc_bytes as i64);
        if delta != 0 {
            let prev = GLOBAL_LIVE_BYTES.fetch_add(delta, Ordering::Relaxed);
            let live = prev.saturating_add(delta).max(0) as u64;
            let mut peak = GLOBAL_PEAK_LIVE_BYTES.load(Ordering::Relaxed);
            while live > peak {
                match GLOBAL_PEAK_LIVE_BYTES.compare_exchange_weak(
                    peak,
                    live,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => peak = actual,
                }
            }
        }
    }
}

thread_local! {
    static TLS_ALLOC: TlsAllocState = const { TlsAllocState::new() };
}

/// Snapshot of global allocator statistics.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct AllocStatsSnapshot {
    pub tracking_installed: bool,
    pub alloc_count: u64,
    pub alloc_bytes: u64,
    pub dealloc_count: u64,
    pub dealloc_bytes: u64,
    pub realloc_count: u64,
    pub live_bytes: u64,
    pub peak_live_bytes: u64,
}

/// Low-overhead counting wrapper around `mimalloc::MiMalloc`.
///
/// Uses thread-local `Cell` counters flushed in batches of 256 so multi-threaded
/// contention is practically zero even with allocation tracking enabled.
pub struct TrackingAllocator;

impl TrackingAllocator {
    #[inline]
    fn record_alloc(size: u64) {
        if !ALLOC_TRACKING_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let _ = TLS_ALLOC.try_with(|tls| {
            if tls.suppress.get() > 0 {
                return;
            }
            tls.monotonic_allocs
                .set(tls.monotonic_allocs.get().wrapping_add(1));
            tls.monotonic_alloc_bytes
                .set(tls.monotonic_alloc_bytes.get().wrapping_add(size));
            tls.pending_allocs
                .set(tls.pending_allocs.get().wrapping_add(1));
            tls.pending_alloc_bytes
                .set(tls.pending_alloc_bytes.get().wrapping_add(size));
            tls.maybe_flush();
        });
    }

    #[inline]
    fn record_dealloc(size: u64) {
        if !ALLOC_TRACKING_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let _ = TLS_ALLOC.try_with(|tls| {
            if tls.suppress.get() > 0 {
                return;
            }
            tls.pending_deallocs
                .set(tls.pending_deallocs.get().wrapping_add(1));
            tls.pending_dealloc_bytes
                .set(tls.pending_dealloc_bytes.get().wrapping_add(size));
            tls.maybe_flush();
        });
    }

    #[inline]
    fn record_realloc(old_size: u64, new_size: u64) {
        if !ALLOC_TRACKING_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let _ = TLS_ALLOC.try_with(|tls| {
            if tls.suppress.get() > 0 {
                return;
            }
            tls.monotonic_allocs
                .set(tls.monotonic_allocs.get().wrapping_add(1));
            tls.monotonic_alloc_bytes
                .set(tls.monotonic_alloc_bytes.get().wrapping_add(new_size));
            tls.pending_allocs
                .set(tls.pending_allocs.get().wrapping_add(1));
            tls.pending_alloc_bytes
                .set(tls.pending_alloc_bytes.get().wrapping_add(new_size));
            tls.pending_dealloc_bytes
                .set(tls.pending_dealloc_bytes.get().wrapping_add(old_size));
            tls.pending_reallocs
                .set(tls.pending_reallocs.get().wrapping_add(1));
            tls.maybe_flush();
        });
    }
}

// SAFETY: Delegates all actual allocations/deallocations directly to `mimalloc::MiMalloc`
// without modifying pointers, sizes, or alignments.
unsafe impl GlobalAlloc for TrackingAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATOR_INSTALLED.store(true, Ordering::Relaxed);
        // SAFETY: Forwarded directly to `MiMalloc::alloc`.
        let ptr = unsafe { MiMalloc.alloc(layout) };
        if !ptr.is_null() {
            Self::record_alloc(layout.size() as u64);
        }
        ptr
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATOR_INSTALLED.store(true, Ordering::Relaxed);
        // SAFETY: Forwarded directly to `MiMalloc::alloc_zeroed`.
        let ptr = unsafe { MiMalloc.alloc_zeroed(layout) };
        if !ptr.is_null() {
            Self::record_alloc(layout.size() as u64);
        }
        ptr
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        Self::record_dealloc(layout.size() as u64);
        // SAFETY: Forwarded directly to `MiMalloc::dealloc`.
        unsafe { MiMalloc.dealloc(ptr, layout) };
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Forwarded directly to `MiMalloc::realloc`.
        let new_ptr = unsafe { MiMalloc.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            Self::record_realloc(layout.size() as u64, new_size as u64);
        }
        new_ptr
    }
}

/// RAII guard suppressing allocation accounting for the profiler's own internal structures.
pub struct SuppressAllocGuard;

impl SuppressAllocGuard {
    #[inline]
    #[must_use]
    pub fn enter() -> Self {
        let _ = TLS_ALLOC.try_with(|tls| tls.suppress.set(tls.suppress.get().saturating_add(1)));
        Self
    }
}

impl Drop for SuppressAllocGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = TLS_ALLOC.try_with(|tls| tls.suppress.set(tls.suppress.get().saturating_sub(1)));
    }
}

/// Flushes the calling thread's pending allocation deltas into global totals.
#[inline]
pub fn flush_thread_alloc_deltas() {
    let _ = TLS_ALLOC.try_with(TlsAllocState::flush_to_global);
}

/// Enables or disables global allocation tracking.
pub fn set_alloc_tracking(enabled: bool) {
    ALLOC_TRACKING_ENABLED.store(enabled, Ordering::Release);
}

#[must_use]
pub fn is_alloc_tracking_enabled() -> bool {
    ALLOC_TRACKING_ENABLED.load(Ordering::Relaxed)
}

/// Resets global allocation counters at the start of a profiling session.
pub fn reset_global_alloc_stats() {
    flush_thread_alloc_deltas();
    GLOBAL_ALLOC_COUNT.store(0, Ordering::Relaxed);
    GLOBAL_ALLOC_BYTES.store(0, Ordering::Relaxed);
    GLOBAL_DEALLOC_COUNT.store(0, Ordering::Relaxed);
    GLOBAL_DEALLOC_BYTES.store(0, Ordering::Relaxed);
    GLOBAL_REALLOC_COUNT.store(0, Ordering::Relaxed);
    GLOBAL_LIVE_BYTES.store(0, Ordering::Relaxed);
    GLOBAL_PEAK_LIVE_BYTES.store(0, Ordering::Relaxed);
}

/// Reads the current thread's monotonic `(alloc_count, alloc_bytes)` counters in ~2 instructions.
#[inline]
#[must_use]
pub fn thread_alloc_counters() -> (u64, u64) {
    TLS_ALLOC
        .try_with(|tls| (tls.monotonic_allocs.get(), tls.monotonic_alloc_bytes.get()))
        .unwrap_or((0, 0))
}

#[must_use]
pub fn snapshot_global_alloc_stats() -> AllocStatsSnapshot {
    flush_thread_alloc_deltas();
    AllocStatsSnapshot {
        tracking_installed: ALLOCATOR_INSTALLED.load(Ordering::Relaxed),
        alloc_count: GLOBAL_ALLOC_COUNT.load(Ordering::Relaxed),
        alloc_bytes: GLOBAL_ALLOC_BYTES.load(Ordering::Relaxed),
        dealloc_count: GLOBAL_DEALLOC_COUNT.load(Ordering::Relaxed),
        dealloc_bytes: GLOBAL_DEALLOC_BYTES.load(Ordering::Relaxed),
        realloc_count: GLOBAL_REALLOC_COUNT.load(Ordering::Relaxed),
        live_bytes: GLOBAL_LIVE_BYTES.load(Ordering::Relaxed).max(0) as u64,
        peak_live_bytes: GLOBAL_PEAK_LIVE_BYTES.load(Ordering::Relaxed),
    }
}
