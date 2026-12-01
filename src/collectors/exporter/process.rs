use crate::collectors::{Collected, Collector, NO_LABELS, blocking, host_system::LazySystem};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{Gauge, IntGauge, IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate};
use tracing::{debug, instrument, warn};

/// Monitors the `mariadb_exporter` process itself
#[derive(Clone)]
pub struct ProcessCollector {
    cpu_percent: Gauge,
    cpu_cores: IntGauge,
    resident_memory_bytes: IntGauge,
    virtual_memory_bytes: IntGauge,
    /// Zero-label vector: absent where the count cannot be read (off Linux), not `0`.
    open_fds: IntGaugeVec,
    start_time_seconds: Gauge,
    system: Arc<Mutex<SystemState>>,
    pid: Pid,
    /// Caps the collector at one in-flight blocking sample; see
    /// [`blocking::offload_coalesced`].
    sample_slot: Arc<tokio::sync::Mutex<()>>,
}

struct SystemState {
    system: LazySystem,
    last_refresh: Option<Instant>,
}

impl Default for ProcessCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessCollector {
    #[must_use]
    #[allow(clippy::expect_used)]
    ///
    /// # Panics
    ///
    /// Panics if metric creation fails.
    pub fn new() -> Self {
        let cpu_percent = Gauge::with_opts(Opts::new(
            "mariadb_exporter_process_cpu_percent",
            "Current CPU usage percentage (matches ps %cpu, can exceed 100%)",
        ))
        .expect("mariadb_exporter_process_cpu_percent");

        let cpu_cores = IntGauge::with_opts(Opts::new(
            "mariadb_exporter_process_cpu_cores",
            "Number of CPU cores available on the system",
        ))
        .expect("mariadb_exporter_process_cpu_cores");

        let resident_memory_bytes = IntGauge::with_opts(Opts::new(
            "mariadb_exporter_process_resident_memory_bytes",
            "Resident memory size in bytes (RSS)",
        ))
        .expect("mariadb_exporter_process_resident_memory_bytes");

        let virtual_memory_bytes = IntGauge::with_opts(Opts::new(
            "mariadb_exporter_process_virtual_memory_bytes",
            "Virtual memory size in bytes (VSZ)",
        ))
        .expect("mariadb_exporter_process_virtual_memory_bytes");

        let open_fds = IntGaugeVec::new(
            Opts::new(
                "mariadb_exporter_process_open_fds",
                "Number of open file descriptors",
            ),
            &NO_LABELS,
        )
        .expect("mariadb_exporter_process_open_fds");

        let start_time_seconds = Gauge::with_opts(Opts::new(
            "mariadb_exporter_process_start_time_seconds",
            "Start time of the process since unix epoch in seconds",
        ))
        .expect("mariadb_exporter_process_start_time_seconds");

        // The handle starts empty and is created on first use. Do not pre-load all
        // processes: only this process is ever refreshed, so nothing is read or kept for
        // the rest of the host.
        let system = LazySystem::new();
        let num_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);

        let system = Arc::new(Mutex::new(SystemState {
            system,
            last_refresh: None,
        }));
        let pid = Pid::from(std::process::id() as usize);

        cpu_cores.set(i64::try_from(num_cpus).unwrap_or(0));

        let start_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        start_time_seconds.set(start_time);

        Self {
            cpu_percent,
            cpu_cores,
            resident_memory_bytes,
            virtual_memory_bytes,
            open_fds,
            start_time_seconds,
            system,
            pid,
            sample_slot: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn collect_stats(&self) {
        let now = Instant::now();

        let mut guard = match self.system.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!("System mutex was poisoned, recovering");
                poisoned.into_inner()
            }
        };
        let state = &mut *guard;
        // Without a handle nothing can be sampled; every gauge keeps its last value.
        let Some(system) = state.system.system_handle("metrics.process") else {
            return;
        };

        let should_wait = state
            .last_refresh
            .is_some_and(|last| now.duration_since(last) < sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);

        if should_wait {
            if let Some(process) = system.process(self.pid) {
                let rss = process.memory();
                let vsz = process.virtual_memory();

                self.resident_memory_bytes
                    .set(i64::try_from(rss).unwrap_or(0));
                self.virtual_memory_bytes
                    .set(i64::try_from(vsz).unwrap_or(0));
            }
            return;
        }

        // Refresh only the exporter process, so no state is kept for unrelated PIDs.
        // `sysinfo` 0.40 holds no `/proc/<pid>/stat` descriptor open between refreshes;
        // earlier versions could keep one per indexed process on Linux.
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[self.pid]),
            true,
            ProcessRefreshKind::nothing()
                .with_memory()
                .with_cpu()
                .without_tasks(),
        );
        state.last_refresh = Some(now);

        if let Some(process) = system.process(self.pid) {
            let cpu = f64::from(process.cpu_usage());
            self.cpu_percent.set(cpu);

            let rss = process.memory();
            let vsz = process.virtual_memory();

            self.resident_memory_bytes
                .set(i64::try_from(rss).unwrap_or(0));
            self.virtual_memory_bytes
                .set(i64::try_from(vsz).unwrap_or(0));

            #[cfg(target_os = "linux")]
            {
                if let Ok(entries) = std::fs::read_dir(format!("/proc/{}/fd", self.pid)) {
                    let fd_count = i64::try_from(entries.count()).unwrap_or(0);
                    self.open_fds.with_label_values(&NO_LABELS).set(fd_count);
                }
            }

            debug!(
                cpu_percent = cpu,
                rss_mb = rss / 1024 / 1024,
                vsz_mb = vsz / 1024 / 1024,
                "collected process metrics"
            );
        }
    }
}

impl Collector for ProcessCollector {
    fn name(&self) -> &'static str {
        "metrics.process"
    }

    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.cpu_percent.clone()))?;
        registry.register(Box::new(self.cpu_cores.clone()))?;
        registry.register(Box::new(self.resident_memory_bytes.clone()))?;
        registry.register(Box::new(self.virtual_memory_bytes.clone()))?;
        registry.register(Box::new(self.open_fds.clone()))?;
        registry.register(Box::new(self.start_time_seconds.clone()))?;
        Ok(())
    }

    #[instrument(skip(self, _pool), level = "debug")]
    fn collect_once<'a>(&'a self, _pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move {
            // Blocking `sysinfo` refresh and `/proc/<pid>/fd` read: never run these on a
            // runtime worker (`nbari/pg_exporter#35`). Only this one PID is refreshed, so
            // the walk is small — but "small" is a property of the host, not of the code,
            // and on a box where every file I/O is taxed by an endpoint-security agent it
            // is the same stall in miniature.
            let collector = self.clone();
            // Deliberately not `?`: a collector `Err` makes the registry withhold every
            // database-dependent family for the scrape, and an optional host-metrics
            // collector must never be able to blank out the database metrics. A sample
            // that did not complete warns and preserves the last good values, exactly
            // like an unreadable `/proc`.
            if let Err(error) = blocking::offload_coalesced("metrics.process", &self.sample_slot, move || {
                collector.collect_stats();
            })
            .await
            {
                warn!("collector.exporter process sample did not complete: {error}");
            }
            Ok(Collected::Fresh)
        })
    }

    /// Deliberately a no-op: these metrics come from the exporter's own process, which is by
    /// definition readable while the exporter is running, so there is no skip path.
    fn reset_metrics(&self) {}

    fn enabled_by_default(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_collector_new() {
        let collector = ProcessCollector::new();
        assert!(collector.start_time_seconds.get() > 0.0);
    }

    #[test]
    fn test_process_collector_registers_without_error() {
        let collector = ProcessCollector::new();
        let registry = Registry::new();
        assert!(collector.register_metrics(&registry).is_ok());
    }

    #[test]
    fn test_process_collector_collects_stats() {
        let collector = ProcessCollector::new();
        collector.collect_stats();

        assert!(collector.resident_memory_bytes.get() > 0);
        assert!(collector.virtual_memory_bytes.get() > 0);
        assert!(collector.virtual_memory_bytes.get() >= collector.resident_memory_bytes.get());
        assert!(collector.cpu_percent.get() >= 0.0);
    }

    #[test]
    fn test_cpu_percent_reasonable() {
        let collector = ProcessCollector::new();
        collector.collect_stats();

        let cpu = collector.cpu_percent.get();
        assert!(cpu >= 0.0);
        assert!(cpu < 10000.0);
    }

    #[test]
    fn test_memory_metrics_reasonable() {
        let collector = ProcessCollector::new();
        collector.collect_stats();

        let rss_mb = collector.resident_memory_bytes.get() / 1024 / 1024;
        let vsz_mb = collector.virtual_memory_bytes.get() / 1024 / 1024;

        assert!(rss_mb > 1);
        assert!(rss_mb < 10_000);
        assert!(vsz_mb > rss_mb);

        // No upper bound on VSZ: it counts reservations, not memory. macOS on arm64
        // maps hundreds of gigabytes of address space into every process, so any
        // fixed ceiling here tests the platform's allocator rather than the collector.
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_file_descriptors_linux() {
        let collector = ProcessCollector::new();
        collector.collect_stats();

        let fd_count = collector.open_fds.with_label_values(&NO_LABELS).get();
        assert!(fd_count >= 3);
        assert!(fd_count > 0);
    }

    #[test]
    fn test_multiple_collections_stable() {
        let collector = ProcessCollector::new();

        for _ in 0..5 {
            collector.collect_stats();
        }

        assert!(collector.resident_memory_bytes.get() > 0);
        assert!(collector.cpu_percent.get() >= 0.0);
    }

    /// Only the exporter's own PID is refreshed: a host-wide refresh would read every
    /// process on each scrape and keep state for all of them.
    #[test]
    #[cfg(target_os = "linux")]
    fn test_process_cache_kept_small_on_linux() {
        let collector = ProcessCollector::new();
        collector.collect_stats();

        let mut state = match collector.system.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let system = state.system.system_handle("test");
        assert!(system.is_some(), "collect_stats created the handle");
        let Some(system) = system else {
            return;
        };

        let process_count = system.processes().len();
        assert!(system.process(collector.pid).is_some());
        assert!(
            process_count <= 8,
            "expected a small process cache, got {process_count}"
        );
    }
}
