use crate::collectors::{Collected, Collector, NO_LABELS, blocking, util::normalize_mariadb_version};
use anyhow::{Result, anyhow};
use futures::future::BoxFuture;
use prometheus::{IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use sysinfo::{MemoryRefreshKind, System};
use tracing::{debug, info_span, instrument, warn};
use tracing_futures::Instrument as _;

/// Environment variable that fixes the `server` label of `mariadb_version_num`.
///
/// The exporter reads it directly, not through the CLI. `tests/cli_env.rs` uses this name
/// to check that deployment files only suggest variables the exporter reads.
pub const SERVER_LABEL_ENV: &str = "MARIADB_EXPORTER_SERVER_LABEL";

/// The `server` label set through [`SERVER_LABEL_ENV`], if any.
#[must_use]
pub fn server_label_from_env() -> Option<String> {
    std::env::var(SERVER_LABEL_ENV).ok()
}

/// Handles `MariaDB` version metrics
#[derive(Clone)]
pub struct VersionCollector {
    mariadb_version_info: IntGaugeVec,
    mariadb_version_num: IntGaugeVec,
    system_memory_total_bytes: IntGaugeVec,
    /// Set once the host's total memory has been read; it never changes afterwards.
    total_memory_read: Arc<AtomicBool>,
    /// Caps the one-time host memory read at one in-flight blocking task.
    total_memory_slot: Arc<tokio::sync::Mutex<()>>,
}

/// Reads the host's total RAM. Only RAM is refreshed: `System::new_all()` would walk
/// every process, disk and network interface on the host just to read one number.
///
/// Blocking: run it through [`blocking::offload_coalesced`]. `Ok(None)` means `sysinfo`
/// has no handle on this platform, which will not change while the process runs; `Err` a
/// read that may work next time (a total of 0 is what an unreadable /proc/meminfo gives).
fn read_host_total_memory() -> Result<Option<u64>, &'static str> {
    match System::new() {
        Ok(mut system) => {
            system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
            match system.total_memory() {
                0 => Err("host memory reads as 0 bytes"),
                total => Ok(Some(total)),
            }
        }
        Err(error) => {
            warn!(
                error = %error,
                "host system information is unavailable; total memory is not reported"
            );
            Ok(None)
        }
    }
}

impl Default for VersionCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl VersionCollector {
    #[must_use]
    #[allow(clippy::expect_used)]
    ///
    /// # Panics
    ///
    /// Panics if metric creation fails.
    pub fn new() -> Self {
        let mariadb_version_info = IntGaugeVec::new(
            Opts::new(
                "mariadb_version_info",
                "MariaDB version information with labels for version details.",
            ),
            &["version", "short_version"],
        )
        .expect("valid mariadb_version_info metric opts");

        let mariadb_version_num = IntGaugeVec::new(
            Opts::new(
                "mariadb_version_num",
                "MariaDB version number formatted as major*10000 + minor*100 + patch",
            ),
            &["server"],
        )
        .expect("valid mariadb_version_num metric opts");

        // Zero-label vector: absent until a real total has been read, never a default 0.
        let system_memory_total_bytes = IntGaugeVec::new(
            Opts::new(
                "mariadb_exporter_system_memory_total_bytes",
                "Total system memory in bytes",
            ),
            &NO_LABELS,
        )
        .expect("mariadb_exporter_system_memory_total_bytes");

        Self {
            mariadb_version_info,
            mariadb_version_num,
            system_memory_total_bytes,
            total_memory_read: Arc::new(AtomicBool::new(false)),
            total_memory_slot: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    #[instrument(skip(self, pool), level = "info", err, fields(db.system = "mysql", otel.kind = "client"))]
    async fn get_server_info(&self, pool: &MySqlPool) -> Result<String> {
        if let Some(server_label) = server_label_from_env() {
            return Ok(server_label);
        }

        let span = info_span!(
            "db.query",
            db.operation = "SELECT",
            db.statement = "SELECT @@hostname, @@port, DATABASE()"
        );
        let server_info =
            sqlx::query_as::<_, (Option<String>, Option<u16>, Option<String>)>(
                "SELECT @@hostname as host, @@port as port, DATABASE() as db",
            )
            .fetch_one(pool)
            .instrument(span)
            .await;

        match server_info {
            Ok((host, port, database)) => {
                let host = host.unwrap_or_else(|| "localhost".to_string());
                let port = port.unwrap_or(3306);
                let db = database.unwrap_or_else(|| {
                    crate::collectors::util::get_default_database()
                        .unwrap_or("mysql")
                        .to_string()
                });
                Ok(format!("{host}:{port}:{db}"))
            }
            Err(e) => {
                debug!(error = %e, "failed to fetch server info; using fallback label from DSN");
                let db = crate::collectors::util::get_default_database().unwrap_or("unknown");
                Ok(format!("unknown:{db}"))
            }
        }
    }

    fn normalize_version(version: &str) -> Result<(String, i64)> {
        let (normalized, num) = normalize_mariadb_version(version);
        if num == 0 && normalized == "0.0.0" {
            return Err(anyhow!("could not parse version from server response: {version}"));
        }
        Ok((normalized, num))
    }

    fn update_version_metrics(
        &self,
        full_version: &str,
        short_version: &str,
        server_label: &str,
        version_num: i64,
    ) {
        // Avoid stale labels if MariaDB is upgraded while exporter stays running.
        self.mariadb_version_info.reset();
        self.mariadb_version_num.reset();

        self.mariadb_version_info
            .with_label_values(&[full_version, short_version])
            .set(1);
        self.mariadb_version_num
            .with_label_values(&[server_label])
            .set(version_num);
    }
}

impl Collector for VersionCollector {
    fn name(&self) -> &'static str {
        "version"
    }

    #[instrument(
        skip(self, registry),
        level = "info",
        err,
        fields(collector = "version")
    )]
    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.mariadb_version_info.clone()))?;
        registry.register(Box::new(self.mariadb_version_num.clone()))?;
        registry.register(Box::new(self.system_memory_total_bytes.clone()))?;
        Ok(())
    }

    #[instrument(skip(self, pool), level = "info", err, fields(collector = "version", otel.kind = "internal"))]
    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move {
            // Host total memory is static, so it is read on the first scrape that gets to
            // run the read and never again. It is a blocking OS read, so it goes to the
            // blocking pool (`nbari/pg_exporter#35`), and it comes before the query so a
            // database outage does not hold back a host value. Deliberately not `?`: a
            // read that did not complete warns and is tried again on the next scrape.
            if !self.total_memory_read.load(Ordering::Acquire) {
                match blocking::offload_coalesced(
                    "version.memory",
                    &self.total_memory_slot,
                    read_host_total_memory,
                )
                .await
                {
                    Ok(Some(Ok(total))) => {
                        if let Some(total) = total {
                            self.system_memory_total_bytes
                                .with_label_values(&NO_LABELS)
                                .set(i64::try_from(total).unwrap_or(i64::MAX));
                        }
                        self.total_memory_read.store(true, Ordering::Release);
                    }
                    Ok(Some(Err(reason))) => {
                        debug!(reason, "host total memory unreadable; trying again next scrape");
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!("collector.version host memory read did not complete: {error}");
                    }
                }
            }

            let span = info_span!(
                "db.query",
                db.system = "mysql",
                db.operation = "SELECT",
                db.statement = "SELECT VERSION()",
                otel.kind = "client"
            );
            let full_version = sqlx::query_scalar::<_, String>("SELECT VERSION()")
                .fetch_one(pool)
                .instrument(span)
                .await?;

            let (short_version, version_num) = Self::normalize_version(&full_version)?;
            let server_label = self.get_server_info(pool).await?;

            self.update_version_metrics(
                &full_version,
                &short_version,
                &server_label,
                version_num,
            );

            Ok(Collected::Fresh)
        })
    }

    /// `SELECT VERSION()` needs no privilege and exists on every supported server, so this
    /// collector has no skip path — a failure is a fault and must preserve the last known
    /// version. The reset is still implemented so the version labels can be cleared if a
    /// caller ever settles this collector; `mariadb_exporter_system_memory_total_bytes` is
    /// read from the exporter host, not the database, so it is deliberately untouched.
    fn reset_metrics(&self) {
        self.mariadb_version_info.reset();
        self.mariadb_version_num.reset();
    }

    fn enabled_by_default(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_version() {
        assert!(matches!(
            VersionCollector::normalize_version("10.5.12-MariaDB"),
            Ok((ref normalized, num))
                if normalized == "10.5.12" && num == 10 * 10000 + 5 * 100 + 12
        ));
    }

    #[test]
    fn test_normalize_version_short() {
        assert!(matches!(
            VersionCollector::normalize_version("11.4"),
            Ok((ref normalized, num))
                if normalized == "11.4.0" && num == 11 * 10000 + 4 * 100
        ));
    }

    #[test]
    fn test_normalize_version_single_component() {
        assert!(matches!(
            VersionCollector::normalize_version("12"),
            Ok((ref normalized, num))
                if normalized == "12.0.0" && num == 12 * 10000
        ));
    }

    #[test]
    fn test_collectors_name() {
        let collector = VersionCollector::new();
        assert_eq!(collector.name(), "version");
    }

    #[test]
    fn test_version_labels_reset_on_update() -> Result<()> {
        let collector = VersionCollector::new();
        let registry = Registry::new();

        collector.register_metrics(&registry)?;

        collector.update_version_metrics(
            "10.5.12-MariaDB",
            "10.5.12",
            "localhost:3306:mysql",
            100_512,
        );
        collector.update_version_metrics(
            "10.6.1-MariaDB",
            "10.6.1",
            "localhost:3306:mysql",
            100_601,
        );

        let metric_families = registry.gather();
        let version_info = metric_families
            .iter()
            .find(|m| m.name() == "mariadb_version_info")
            .ok_or_else(|| anyhow!("mariadb_version_info should exist"))?;
        assert_eq!(version_info.get_metric().len(), 1);

        let version_num = metric_families
            .iter()
            .find(|m| m.name() == "mariadb_version_num")
            .ok_or_else(|| anyhow!("mariadb_version_num should exist"))?;
        assert_eq!(version_num.get_metric().len(), 1);

        Ok(())
    }
}
