//! Process monitoring for the ATM daemon.
//!
//! Tracks CPU and memory usage of the daemon process, providing:
//! - Periodic logging of resource usage
//! - Alerts when thresholds are exceeded
//! - Metrics for external monitoring integration
//!
//! # Panic-Free Guarantees
//!
//! All code follows CLAUDE.md panic-free policy:
//! - No `.unwrap()`, `.expect()`, `panic!()`, `unreachable!()`, `todo!()`
//! - Uses pattern matching and `unwrap_or` for fallible operations

use std::process;
use std::time::Duration;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::time::interval;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Memory usage warning threshold in MB.
pub const HIGH_MEMORY_THRESHOLD_MB: u64 = 100;

/// CPU usage warning threshold (percentage).
pub const HIGH_CPU_THRESHOLD_PERCENT: f32 = 80.0;

/// How often to sample metrics.
pub const METRICS_INTERVAL: Duration = Duration::from_secs(60);

/// Current process metrics snapshot.
#[derive(Debug, Clone, Default)]
pub struct ProcessMetrics {
    /// Memory usage in bytes
    pub memory_bytes: u64,

    /// Memory usage in megabytes (convenience)
    pub memory_mb: u64,

    /// CPU usage as percentage (0.0 - 100.0+)
    pub cpu_percent: f32,

    /// Whether memory is above threshold
    pub memory_high: bool,

    /// Whether CPU is above threshold
    pub cpu_high: bool,
}

impl ProcessMetrics {
    /// Returns true if any metric is above its threshold.
    pub fn is_any_high(&self) -> bool {
        self.memory_high || self.cpu_high
    }
}

/// Process monitor for tracking daemon resource usage.
///
/// Uses the `sysinfo` crate to query process metrics.
/// The monitor must be refreshed before reading metrics.
pub struct ProcessMonitor {
    system: System,
    pid: Pid,
    memory_threshold_mb: u64,
    cpu_threshold_percent: f32,
}

impl ProcessMonitor {
    /// Creates a new process monitor for the current process.
    pub fn new() -> Self {
        Self::with_thresholds(HIGH_MEMORY_THRESHOLD_MB, HIGH_CPU_THRESHOLD_PERCENT)
    }

    /// Creates a process monitor with custom thresholds.
    pub fn with_thresholds(memory_threshold_mb: u64, cpu_threshold_percent: f32) -> Self {
        Self {
            system: System::new(),
            pid: Pid::from_u32(process::id()),
            memory_threshold_mb,
            cpu_threshold_percent,
        }
    }

    /// Refreshes process information and returns current metrics.
    ///
    /// Note: sysinfo requires two refresh calls with a delay to get accurate
    /// CPU usage. For periodic monitoring, the previous refresh serves as
    /// the baseline, so single refresh works after the first call.
    ///
    /// Linux sysinfo 0.32.1 computes process CPU usage only on the all-process
    /// path. Refresh only CPU and memory, and discard entries for dead PIDs.
    pub fn refresh(&mut self) -> ProcessMetrics {
        // This is the daemon's only sysinfo user. Don't cache /proc stat files.
        static NO_STAT_CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        NO_STAT_CACHE.get_or_init(|| sysinfo::set_open_files_limit(0));
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::new().with_cpu().with_memory(),
        );

        let sample = self
            .system
            .process(self.pid)
            .map(|p| (p.memory(), p.cpu_usage()));

        metrics_from_sample(sample, self.memory_threshold_mb, self.cpu_threshold_percent)
    }

    /// Returns the current memory threshold in MB.
    pub fn memory_threshold_mb(&self) -> u64 {
        self.memory_threshold_mb
    }

    /// Returns the current CPU threshold as percentage.
    pub fn cpu_threshold_percent(&self) -> f32 {
        self.cpu_threshold_percent
    }
}

impl Default for ProcessMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// Applies ATM's thresholds to resident bytes and sysinfo's CPU percentage.
fn metrics_from_sample(
    sample: Option<(u64, f32)>,
    memory_threshold_mb: u64,
    cpu_threshold_percent: f32,
) -> ProcessMetrics {
    let (memory_bytes, cpu_percent) = sample.unwrap_or((0, 0.0));
    let memory_mb = memory_bytes / 1024 / 1024;
    let memory_high = memory_mb > memory_threshold_mb;
    let cpu_high = cpu_percent > cpu_threshold_percent;

    ProcessMetrics {
        memory_bytes,
        memory_mb,
        cpu_percent,
        memory_high,
        cpu_high,
    }
}

/// Spawns the metrics monitoring task.
///
/// This task periodically logs resource usage and warns when thresholds
/// are exceeded. Uses cooperative shutdown via CancellationToken.
///
/// # Arguments
///
/// * `cancel_token` - Token for graceful shutdown
///
/// # Returns
///
/// A join handle for the spawned task.
pub fn spawn_monitor_task(cancel_token: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut monitor = None;
        let mut tick = interval(METRICS_INTERVAL);
        info!(
            memory_threshold_mb = HIGH_MEMORY_THRESHOLD_MB,
            cpu_threshold_percent = HIGH_CPU_THRESHOLD_PERCENT,
            interval_secs = METRICS_INTERVAL.as_secs(),
            "Process monitor started"
        );

        loop {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                sample = async {
                    tick.tick().await;
                    let (send, mut receive) = tokio::sync::oneshot::channel();
                    let previous: Option<ProcessMonitor> = monitor.take();
                    std::thread::Builder::new().spawn(move || {
                        let mut monitor = previous.unwrap_or_default();
                        let metrics = monitor.refresh();
                        let _ = send.send((monitor, metrics));
                    })?;
                    // Keep a slow scan pending, rather than spawning another.
                    let result = tokio::select! {
                        result = &mut receive => result,
                        _ = tokio::time::sleep(METRICS_INTERVAL) => {
                            warn!("Process monitor refresh exceeded its interval");
                            receive.await
                        }
                    };
                    result.map_err(std::io::Error::other)
                } => {
                    let Ok((updated, metrics)) = sample.inspect_err(|error| warn!(%error, "Process monitor sampling stopped")) else { break };
                    log_metrics(&metrics, &updated);
                    monitor = Some(updated);
                },
            }
        }
        info!("Process monitor shutting down");
        debug!("Process monitor task completed");
    })
}

/// Logs current metrics, warning if thresholds are exceeded.
fn log_metrics(metrics: &ProcessMetrics, monitor: &ProcessMonitor) {
    if metrics.memory_high {
        warn!(
            memory_mb = metrics.memory_mb,
            threshold_mb = monitor.memory_threshold_mb(),
            cpu_percent = format!("{:.1}", metrics.cpu_percent),
            "HIGH MEMORY: Daemon memory usage above threshold"
        );
    } else if metrics.cpu_high {
        warn!(
            memory_mb = metrics.memory_mb,
            cpu_percent = format!("{:.1}", metrics.cpu_percent),
            threshold_percent = monitor.cpu_threshold_percent(),
            "HIGH CPU: Daemon CPU usage above threshold"
        );
    } else {
        info!(
            memory_mb = metrics.memory_mb,
            cpu_percent = format!("{:.1}", metrics.cpu_percent),
            "Daemon resource usage"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metrics_from_missing_or_zero_sample() {
        for sample in [None, Some((0, 0.0))] {
            let metrics =
                metrics_from_sample(sample, HIGH_MEMORY_THRESHOLD_MB, HIGH_CPU_THRESHOLD_PERCENT);
            assert_eq!(metrics.memory_bytes, 0);
            assert_eq!(metrics.memory_mb, 0);
            assert_eq!(metrics.cpu_percent, 0.0);
            assert!(!metrics.memory_high);
            assert!(!metrics.cpu_high);
            assert!(!metrics.is_any_high());
        }
    }

    #[test]
    fn test_metrics_preserve_cpu_sample_and_strict_threshold() {
        for (cpu_percent, threshold, expected_high) in [
            (12.5, 80.0, false),
            (80.0, 80.0, false),
            (80.5, 80.0, true),
            (100.0, 80.0, true),
            (250.0, 80.0, true),
            (100.0, 150.0, false),
        ] {
            let metrics =
                metrics_from_sample(Some((50 * 1024 * 1024, cpu_percent)), 100, threshold);
            assert_eq!(metrics.memory_bytes, 50 * 1024 * 1024);
            assert_eq!(metrics.memory_mb, 50);
            assert_eq!(metrics.cpu_percent, cpu_percent);
            assert!(!metrics.memory_high);
            assert_eq!(
                metrics.cpu_high, expected_high,
                "CPU {cpu_percent}, threshold {threshold}"
            );
        }
    }

    #[test]
    fn test_metrics_floor_mib_before_strict_memory_threshold() {
        const MIB: u64 = 1024 * 1024;
        for (bytes, expected_mb, expected_high) in [
            (100 * MIB - 1, 99, false),
            (100 * MIB, 100, false),
            (101 * MIB - 1, 100, false),
            (101 * MIB, 101, true),
        ] {
            let metrics = metrics_from_sample(Some((bytes, 0.0)), 100, 80.0);
            assert_eq!(metrics.memory_bytes, bytes);
            assert_eq!(metrics.memory_mb, expected_mb, "bytes {bytes}");
            assert_eq!(metrics.cpu_percent, 0.0);
            assert_eq!(metrics.memory_high, expected_high, "bytes {bytes}");
            assert!(!metrics.cpu_high);
        }
    }

    #[test]
    fn test_metrics_repeated_samples_and_combined_flags() {
        for (memory_mb, cpu_percent, memory_high, cpu_high, any_high) in [
            (0, 0.0, false, false, false),
            (101, 0.0, true, false, true),
            (0, 80.5, false, true, true),
            (101, 80.5, true, true, true),
        ] {
            let sample = Some((memory_mb * 1024 * 1024, cpu_percent));
            for _ in 0..2 {
                let metrics = metrics_from_sample(sample, 100, 80.0);
                assert_eq!(metrics.memory_bytes, memory_mb * 1024 * 1024);
                assert_eq!(metrics.memory_mb, memory_mb);
                assert_eq!(metrics.cpu_percent, cpu_percent);
                assert_eq!(metrics.memory_high, memory_high);
                assert_eq!(metrics.cpu_high, cpu_high);
                assert_eq!(metrics.is_any_high(), any_high);
            }
        }
    }

    #[test]
    fn test_process_metrics_default() {
        let metrics = ProcessMetrics::default();
        assert_eq!(metrics.memory_bytes, 0);
        assert_eq!(metrics.memory_mb, 0);
        assert_eq!(metrics.cpu_percent, 0.0);
        assert!(!metrics.memory_high);
        assert!(!metrics.cpu_high);
        assert!(!metrics.is_any_high());
    }

    #[test]
    fn test_process_metrics_high_memory() {
        let metrics = ProcessMetrics {
            memory_bytes: 200 * 1024 * 1024,
            memory_mb: 200,
            cpu_percent: 10.0,
            memory_high: true,
            cpu_high: false,
        };
        assert!(metrics.is_any_high());
    }

    #[test]
    fn test_process_metrics_high_cpu() {
        let metrics = ProcessMetrics {
            memory_bytes: 50 * 1024 * 1024,
            memory_mb: 50,
            cpu_percent: 95.0,
            memory_high: false,
            cpu_high: true,
        };
        assert!(metrics.is_any_high());
    }

    #[test]
    fn test_monitor_creation() {
        let monitor = ProcessMonitor::new();
        assert_eq!(monitor.memory_threshold_mb(), HIGH_MEMORY_THRESHOLD_MB);
        assert_eq!(monitor.cpu_threshold_percent(), HIGH_CPU_THRESHOLD_PERCENT);
    }

    #[test]
    fn test_monitor_custom_thresholds() {
        let monitor = ProcessMonitor::with_thresholds(50, 50.0);
        assert_eq!(monitor.memory_threshold_mb(), 50);
        assert_eq!(monitor.cpu_threshold_percent(), 50.0);
    }

    #[test]
    fn test_monitor_refresh_returns_metrics() {
        let mut monitor = ProcessMonitor::new();
        let metrics = monitor.refresh();

        // We should get some memory usage (process is running)
        assert!(metrics.memory_bytes > 0);
        assert!(metrics.memory_mb > 0 || metrics.memory_bytes < 1024 * 1024);

        // CPU might be 0.0 on first call (no baseline yet)
        // Just verify it's a valid number
        assert!(metrics.cpu_percent.is_finite());
        assert!(metrics.cpu_percent >= 0.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refresh_does_not_hold_processes_or_stat_fds_after_children_exit() {
        use std::process::{Command, Stdio};

        // Other tests can sample the same children and open their stat files.
        if crate::eventlog::test_support::isolated(
            "monitor::tests::refresh_does_not_hold_processes_or_stat_fds_after_children_exit",
        ) {
            return;
        }
        let mut monitor = ProcessMonitor::new();
        let mut children: Vec<_> = (0..8)
            .map(|_| {
                // Keep each child live until its stdin closes, not for a time window.
                Command::new("/bin/sh")
                    .args(["-c", "read -r line || exit 0"])
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let pids: Vec<_> = children.iter().map(std::process::Child::id).collect();
        let stat_files: Vec<_> = pids.iter().map(|id| format!("/proc/{id}/")).collect();
        let open_child_stats = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| entry.ok()?.path().read_link().ok())
                .filter(|path| {
                    let path = path.to_string_lossy();
                    path.contains("/stat")
                        && stat_files.iter().any(|prefix| path.starts_with(prefix))
                })
                .count()
        };
        monitor.refresh();
        let live_fds = open_child_stats();
        for child in &mut children {
            assert!(child.wait().unwrap().success()); // wait closes the piped stdin first
        }
        monitor.refresh();
        let dead_records = pids
            .iter()
            .filter(|id| monitor.system.process(Pid::from_u32(**id)).is_some())
            .count();
        assert_eq!(
            (dead_records, live_fds, open_child_stats()),
            (0, 0, 0),
            "(reaped children cached, stat fds while live, stat fds after reaping)"
        );
    }

    #[test]
    fn test_constants() {
        assert_eq!(HIGH_MEMORY_THRESHOLD_MB, 100);
        assert_eq!(HIGH_CPU_THRESHOLD_PERCENT, 80.0);
        assert_eq!(METRICS_INTERVAL, Duration::from_secs(60));
    }
}
