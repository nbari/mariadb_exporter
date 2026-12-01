//! Host memory and swap gauges.
//!
//! Values come from `sysinfo` and are exposed as raw building blocks (total,
//! available, free, used, and the swap equivalents) rather than a single
//! pre-computed "used %". This mirrors `node_exporter`, letting dashboards derive
//! utilization however they prefer, typically:
//!
//! ```promql
//! (mariadb_system_memory_total_bytes - mariadb_system_memory_available_bytes)
//!     / mariadb_system_memory_total_bytes
//! ```
//!
//! # Platform note
//!
//! On Linux, `available` is the kernel's `MemAvailable` (an estimate of memory
//! obtainable without swapping, so it counts reclaimable page cache). On FreeBSD
//! `sysinfo` (0.40 and later) adds the inactive and cache pages and the buffer space to
//! the free pages; before 0.40 it reported `available == free`, which understated what
//! could be reclaimed.

use crate::collectors::{Collected, Collector, NO_LABELS, blocking, host_system::LazySystem};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use std::sync::{Arc, Mutex};
#[cfg(not(target_os = "linux"))]
use sysinfo::{MemoryRefreshKind, System};
use tracing::{debug, instrument, warn};

/// Converts a `u64` byte count into the `i64` a Prometheus `IntGauge` stores,
/// saturating instead of wrapping on the (practically impossible) overflow.
#[inline]
fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// One host memory reading, in bytes.
#[derive(Debug, PartialEq, Eq)]
struct MemorySample {
    total: u64,
    available: u64,
    free: u64,
    used: u64,
    swap_total: u64,
    swap_used: u64,
    swap_free: u64,
}

/// Parses `/proc/meminfo` into a [`MemorySample`], computing used memory as `sysinfo`
/// does (`MemTotal - MemAvailable`, `SwapTotal - SwapFree`).
///
/// Every field it is computed from must be present with a number, and `MemTotal` must be
/// non-zero: a partial or empty file is not published as zeros.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(contents: &str) -> Result<MemorySample, String> {
    let field = |name: &str| {
        contents
            .lines()
            .find_map(|line| {
                let (key, rest) = line.split_once(':')?;
                (key.trim() == name)
                    .then(|| rest.split_whitespace().next()?.parse::<u64>().ok())?
            })
            // /proc/meminfo reports KiB, though it says "kB".
            .map(|kib| kib.saturating_mul(1024))
            .ok_or_else(|| format!("/proc/meminfo has no readable {name}"))
    };
    let total = field("MemTotal")?;
    if total == 0 {
        return Err("MemTotal is 0".to_string());
    }
    let available = field("MemAvailable")?;
    let free = field("MemFree")?;
    let swap_total = field("SwapTotal")?;
    let swap_free = field("SwapFree")?;
    Ok(MemorySample {
        total,
        available,
        free,
        used: total.saturating_sub(available),
        swap_total,
        swap_used: swap_total.saturating_sub(swap_free),
        swap_free,
    })
}


/// Exposes host memory and swap usage in bytes.
///
/// **Gauges (bytes):**
/// - `mariadb_system_memory_total_bytes`
/// - `mariadb_system_memory_available_bytes`
/// - `mariadb_system_memory_free_bytes`
/// - `mariadb_system_memory_used_bytes`
/// - `mariadb_system_swap_total_bytes`
/// - `mariadb_system_swap_used_bytes`
/// - `mariadb_system_swap_free_bytes`
#[derive(Clone)]
pub struct MemoryCollector {
    total: IntGaugeVec,
    available: IntGaugeVec,
    free: IntGaugeVec,
    used: IntGaugeVec,
    swap_total: IntGaugeVec,
    swap_used: IntGaugeVec,
    swap_free: IntGaugeVec,
    /// The `sysinfo` handle for platforms other than Linux, which parses /proc/meminfo
    /// itself (see [`MemoryCollector::read_sample`]).
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    system: Arc<Mutex<LazySystem>>,
    /// Caps the collector at one in-flight blocking sample; see
    /// [`blocking::offload_coalesced`].
    sample_slot: Arc<tokio::sync::Mutex<()>>,
}

impl Default for MemoryCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryCollector {
    /// Creates a new `MemoryCollector` with all gauges initialized.
    ///
    /// # Panics
    ///
    /// Panics if metric creation fails, which only happens with an invalid
    /// metric name and therefore never at runtime.
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let total = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_memory_total_bytes",
            "Total physical memory on the host in bytes",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_memory_total_bytes");

        let available = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_memory_available_bytes",
            "Memory available for new allocations without swapping in bytes \
             (free plus reclaimable memory)",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_memory_available_bytes");

        let free = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_memory_free_bytes",
            "Unused physical memory on the host in bytes",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_memory_free_bytes");

        let used = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_memory_used_bytes",
            "Used physical memory on the host in bytes",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_memory_used_bytes");

        let swap_total = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_swap_total_bytes",
            "Total swap space on the host in bytes",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_swap_total_bytes");

        let swap_used = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_swap_used_bytes",
            "Used swap space on the host in bytes",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_swap_used_bytes");

        let swap_free = IntGaugeVec::new(
            Opts::new(
            "mariadb_system_swap_free_bytes",
            "Free swap space on the host in bytes",
        ),
            &NO_LABELS,
        )
        .expect("mariadb_system_swap_free_bytes");

        // The handle is created on first use and starts empty; only memory is ever
        // refreshed, so no process/CPU state is cached (avoiding the /proc FD growth
        // that full process scans can cause on Linux).
        let system = Arc::new(Mutex::new(LazySystem::new()));

        Self {
            total,
            available,
            free,
            used,
            swap_total,
            swap_used,
            swap_free,
            system,
            sample_slot: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Reads host memory. Linux parses `/proc/meminfo` once and publishes from that same
    /// read: `sysinfo` leaves a field it does not find at zero, so a partial file would
    /// publish invented zeros, and validating one read while publishing another can mix
    /// two files. Other platforms use `sysinfo`.
    #[cfg(target_os = "linux")]
    // Same signature as the other platforms' version, which reads the `sysinfo` handle.
    #[allow(clippy::unused_self)]
    fn read_sample(&self) -> Option<MemorySample> {
        match std::fs::read_to_string("/proc/meminfo")
            .map_err(|e| e.to_string())
            .and_then(|contents| parse_meminfo(&contents))
        {
            Ok(sample) => Some(sample),
            Err(reason) => {
                warn!(reason, "host memory is unreadable; not publishing the memory gauges");
                None
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn read_sample(&self) -> Option<MemorySample> {
        let mut guard = match self.system.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!("system memory mutex was poisoned, recovering");
                poisoned.into_inner()
            }
        };
        // Without a handle there is nothing to read; the gauges keep their last values.
        let system = guard.system_handle("system.memory")?;
        // A fresh handle per sample: `sysinfo` keeps the previous values when a refresh
        // fails, so a reused handle would serve the old total as current. A new one starts
        // at zero, which the check below catches. It holds no processes, so it is cheap.
        match System::new() {
            Ok(fresh) => *system = fresh,
            Err(error) => {
                warn!(error = %error, "could not create a host system handle; memory not updated");
                return None;
            }
        }
        system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram().with_swap());
        // A host always has memory: a total of 0 means the source could not be read.
        if system.total_memory() == 0 {
            warn!("host memory reads as 0 bytes; not publishing the memory gauges");
            return None;
        }
        Some(MemorySample {
            total: system.total_memory(),
            available: system.available_memory(),
            free: system.free_memory(),
            used: system.used_memory(),
            swap_total: system.total_swap(),
            swap_used: system.used_swap(),
            swap_free: system.free_swap(),
        })
    }

    /// Publishes one complete sample; an unreadable one keeps the last good values, which
    /// are absent until a first good sample.
    fn collect_stats(&self) {
        let Some(sample) = self.read_sample() else {
            return;
        };
        self.total.with_label_values(&NO_LABELS).set(to_i64(sample.total));
        self.available.with_label_values(&NO_LABELS).set(to_i64(sample.available));
        self.free.with_label_values(&NO_LABELS).set(to_i64(sample.free));
        self.used.with_label_values(&NO_LABELS).set(to_i64(sample.used));
        self.swap_total.with_label_values(&NO_LABELS).set(to_i64(sample.swap_total));
        self.swap_used.with_label_values(&NO_LABELS).set(to_i64(sample.swap_used));
        self.swap_free.with_label_values(&NO_LABELS).set(to_i64(sample.swap_free));
        debug!(
            total_mb = sample.total / 1024 / 1024,
            used_mb = sample.used / 1024 / 1024,
            "updated host memory metrics"
        );
    }
}

impl Collector for MemoryCollector {
    fn name(&self) -> &'static str {
        "system.memory"
    }

    #[instrument(skip(self, registry), level = "info", err, fields(collector = "system.memory"))]
    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.total.clone()))?;
        registry.register(Box::new(self.available.clone()))?;
        registry.register(Box::new(self.free.clone()))?;
        registry.register(Box::new(self.used.clone()))?;
        registry.register(Box::new(self.swap_total.clone()))?;
        registry.register(Box::new(self.swap_used.clone()))?;
        registry.register(Box::new(self.swap_free.clone()))?;
        Ok(())
    }

    /// Always `Fresh`: `sysinfo` reads kernel memory counters that are always
    /// present on every supported platform, so there is no "source unavailable"
    /// path to settle.
    #[instrument(skip(self, _pool), level = "debug")]
    fn collect_once<'a>(&'a self, _pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move {
            // Blocking `sysinfo` refresh: never run this on a runtime worker
            // (`nbari/pg_exporter#35`).
            let collector = self.clone();
            // Deliberately not `?`: a collector `Err` makes the registry withhold every
            // database-dependent family for the scrape, and an optional host-metrics
            // collector must never be able to blank out the database metrics. A sample
            // that did not complete warns and preserves the last good values, exactly
            // like an unreadable `/proc`.
            if let Err(error) = blocking::offload_coalesced("system.memory", &self.sample_slot, move || {
                collector.collect_stats();
            })
            .await
            {
                warn!("collector.system memory sample did not complete: {error}");
            }
            Ok(Collected::Fresh)
        })
    }

    /// No-op: this collector has no skip path, so it is never settled, and its
    /// metrics are scalars that cannot be removed while registered.
    fn reset_metrics(&self) {
        // Nothing to remove.
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_needs_every_field_it_is_computed_from() {
        let full = "MemTotal:       16000000 kB\nMemFree:         2000000 kB\n\
                    MemAvailable:    8000000 kB\nSwapTotal:        1000 kB\n\
                    SwapFree:          400 kB\n";
        assert_eq!(
            parse_meminfo(full),
            Ok(MemorySample {
                total: 16_000_000 * 1024,
                available: 8_000_000 * 1024,
                free: 2_000_000 * 1024,
                used: 8_000_000 * 1024,
                swap_total: 1000 * 1024,
                swap_used: 600 * 1024,
                swap_free: 400 * 1024,
            })
        );
        assert!(parse_meminfo("MemTotal:       16000000 kB\n").is_err());
        assert!(parse_meminfo("").is_err());
        assert!(parse_meminfo(&full.replace("16000000", "0")).is_err());
    }

    #[test]
    fn collector_name_is_system_memory() {
        assert_eq!(MemoryCollector::new().name(), "system.memory");
    }

    #[test]
    fn collector_is_disabled_by_default() {
        assert!(!MemoryCollector::new().enabled_by_default());
    }

    #[test]
    fn register_metrics_succeeds() {
        let registry = Registry::new();
        assert!(MemoryCollector::new().register_metrics(&registry).is_ok());
    }

    #[test]
    fn collect_stats_reports_total_memory() {
        let collector = MemoryCollector::new();
        collector.collect_stats();

        assert!(
            collector.total.with_label_values(&NO_LABELS).get() > 0,
            "total memory should be greater than zero"
        );
        assert!(collector.available.with_label_values(&NO_LABELS).get() >= 0);
        assert!(collector.used.with_label_values(&NO_LABELS).get() >= 0);
        assert!(
            collector.used.with_label_values(&NO_LABELS).get() <= collector.total.with_label_values(&NO_LABELS).get(),
            "used memory cannot exceed total memory"
        );
    }

    #[test]
    fn to_i64_saturates_instead_of_wrapping() {
        assert_eq!(to_i64(0), 0);
        assert_eq!(to_i64(1024), 1024);
        assert_eq!(to_i64(u64::MAX), i64::MAX);
    }

    #[test]
    fn multiple_collections_are_stable() {
        let collector = MemoryCollector::new();
        for _ in 0..3 {
            collector.collect_stats();
        }
        assert!(collector.total.with_label_values(&NO_LABELS).get() > 0);
    }

    #[test]
    fn reset_metrics_keeps_scalar_gauges_registered() {
        let collector = MemoryCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry).unwrap();
        collector.collect_stats();

        Collector::reset_metrics(&collector);

        // Scalars cannot be removed once registered; the contract for this
        // collector is that it never skips, so the family must stay present.
        assert!(
            registry
                .gather()
                .iter()
                .any(|f| f.name() == "mariadb_system_memory_total_bytes"),
            "memory family must remain after a no-op reset"
        );
    }
}
