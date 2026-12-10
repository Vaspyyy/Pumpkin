use serde::{Deserialize, Serialize};

/// OS-level process resource snapshot captured at session start and end.
#[expect(
    clippy::unsafe_derive_deserialize,
    reason = "ProcessMetrics holds plain numeric counters; unsafe is only in libc::getrusage"
)]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessMetrics {
    pub rss_bytes: u64,
    pub peak_rss_bytes: u64,
    pub virtual_bytes: u64,
    pub thread_count: u64,
    pub cpu_user_ms: f64,
    pub cpu_sys_ms: f64,
    pub minor_page_faults: u64,
    pub major_page_faults: u64,
    pub voluntary_ctxt_switches: u64,
    pub involuntary_ctxt_switches: u64,
    pub logical_cpus: usize,
}

/// Delta between two [`ProcessMetrics`] snapshots over a profiling session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessDelta {
    pub start_rss_bytes: u64,
    pub end_rss_bytes: u64,
    pub peak_rss_bytes: u64,
    pub thread_count: u64,
    pub logical_cpus: usize,
    pub cpu_user_ms: f64,
    pub cpu_sys_ms: f64,
    pub effective_cores_used: f64,
    pub minor_page_faults: u64,
    pub major_page_faults: u64,
    pub voluntary_ctxt_switches: u64,
    pub involuntary_ctxt_switches: u64,
}

impl ProcessMetrics {
    #[must_use]
    pub fn capture() -> Self {
        let mut m = Self {
            logical_cpus: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            ..Self::default()
        };

        #[cfg(target_os = "linux")]
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(val) = line.strip_prefix("VmRSS:") {
                    m.rss_bytes = parse_kb_field(val);
                } else if let Some(val) = line.strip_prefix("VmHWM:") {
                    m.peak_rss_bytes = parse_kb_field(val);
                } else if let Some(val) = line.strip_prefix("VmSize:") {
                    m.virtual_bytes = parse_kb_field(val);
                } else if let Some(val) = line.strip_prefix("Threads:") {
                    m.thread_count = val.trim().parse().unwrap_or(0);
                }
            }
        }

        #[cfg(unix)]
        {
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
            // SAFETY: `getrusage` writes into the valid `rusage` pointer for `RUSAGE_SELF`.
            let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
            if rc == 0 {
                // SAFETY: `getrusage` succeeded and initialized `usage`.
                let usage = unsafe { usage.assume_init() };
                m.cpu_user_ms = (usage.ru_utime.tv_sec as f64) * 1000.0
                    + (usage.ru_utime.tv_usec as f64) / 1000.0;
                m.cpu_sys_ms = (usage.ru_stime.tv_sec as f64) * 1000.0
                    + (usage.ru_stime.tv_usec as f64) / 1000.0;
                m.minor_page_faults = usage.ru_minflt.max(0) as u64;
                m.major_page_faults = usage.ru_majflt.max(0) as u64;
                m.voluntary_ctxt_switches = usage.ru_nvcsw.max(0) as u64;
                m.involuntary_ctxt_switches = usage.ru_nivcsw.max(0) as u64;
            }
        }

        m
    }

    #[must_use]
    pub fn delta_to(&self, end: &Self, wall_ms: f64) -> ProcessDelta {
        let user_ms = (end.cpu_user_ms - self.cpu_user_ms).max(0.0);
        let sys_ms = (end.cpu_sys_ms - self.cpu_sys_ms).max(0.0);
        let effective_cores = if wall_ms > 0.0 {
            (user_ms + sys_ms) / wall_ms
        } else {
            0.0
        };
        ProcessDelta {
            start_rss_bytes: self.rss_bytes,
            end_rss_bytes: end.rss_bytes,
            peak_rss_bytes: end.peak_rss_bytes.max(self.peak_rss_bytes),
            thread_count: end.thread_count,
            logical_cpus: end.logical_cpus,
            cpu_user_ms: user_ms,
            cpu_sys_ms: sys_ms,
            effective_cores_used: effective_cores,
            minor_page_faults: end.minor_page_faults.saturating_sub(self.minor_page_faults),
            major_page_faults: end.major_page_faults.saturating_sub(self.major_page_faults),
            voluntary_ctxt_switches: end
                .voluntary_ctxt_switches
                .saturating_sub(self.voluntary_ctxt_switches),
            involuntary_ctxt_switches: end
                .involuntary_ctxt_switches
                .saturating_sub(self.involuntary_ctxt_switches),
        }
    }
}

#[cfg(target_os = "linux")]
fn parse_kb_field(field: &str) -> u64 {
    field
        .split_whitespace()
        .next()
        .and_then(|num| num.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1024)
}
