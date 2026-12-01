use super::certificate::parse_ssl_timestamp;
use crate::collectors::{
    Collected, Collector, NO_LABELS,
    util::{DeniedOnce, QueryFailure, classify_query_error},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{GaugeVec, IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tracing::{debug, info, info_span, instrument, warn};
use tracing_futures::Instrument as _;

/// Collector for SSL/TLS status metrics.
///
/// Whether the server has TLS is the server-wide `@@have_ssl`. The TLS version, cipher and
/// certificate dates are `Ssl_*` status values, which `MariaDB` fills in only for a
/// connection that itself uses TLS, so they describe the exporter's own connection: with a
/// plaintext or Unix-socket DSN they are unknown and their series are removed, never set
/// to `0`.
#[derive(Clone)]
pub struct SslStatusCollector {
    server_configured: IntGaugeVec,
    version_info: IntGaugeVec,
    cert_not_before_seconds: GaugeVec,
    cert_not_after_seconds: GaugeVec,
    denied: DeniedOnce,
    /// Ensures the "connection is not TLS" note is logged once, not on every scrape.
    plaintext_noted: Arc<AtomicBool>,
}

impl SslStatusCollector {
    #[must_use]
    #[allow(clippy::expect_used)]
    /// Create a new SSL status collector.
    ///
    /// # Panics
    ///
    /// Panics if metric names are invalid (should not occur with static names).
    pub fn new() -> Self {
        // Zero-label vectors: `0` is a factual claim ("TLS is off") that must never be
        // published when the exporter simply could not read the server's TLS state.
        let server_configured = IntGaugeVec::new(
            Opts::new(
                "mariadb_ssl_server_configured",
                "Whether the MariaDB server has SSL/TLS configured (1) or not (0)",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_ssl_server_configured metric");

        let version_info = IntGaugeVec::new(
            Opts::new(
                "mariadb_ssl_version_info",
                "TLS version and cipher of the exporter's connection to the server",
            ),
            &["version", "cipher"],
        )
        .expect("valid mariadb_ssl_version_info metric");

        let cert_not_before_seconds = GaugeVec::new(
            Opts::new(
                "mariadb_ssl_cert_not_before_seconds",
                "Unix timestamp of the SSL certificate's not-before date",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_ssl_cert_not_before_seconds metric");

        let cert_not_after_seconds = GaugeVec::new(
            Opts::new(
                "mariadb_ssl_cert_not_after_seconds",
                "Unix timestamp of the SSL certificate's not-after (expiration) date",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_ssl_cert_not_after_seconds metric");

        Self {
            server_configured,
            version_info,
            cert_not_before_seconds,
            cert_not_after_seconds,
            denied: DeniedOnce::default(),
            plaintext_noted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Get server configured metric.
    #[must_use]
    pub const fn server_configured(&self) -> &IntGaugeVec {
        &self.server_configured
    }

    /// Get version info metric.
    #[must_use]
    pub const fn version_info(&self) -> &IntGaugeVec {
        &self.version_info
    }

    /// Get certificate not before metric.
    #[must_use]
    pub const fn cert_not_before_seconds(&self) -> &GaugeVec {
        &self.cert_not_before_seconds
    }

    /// Get certificate not after metric.
    #[must_use]
    pub const fn cert_not_after_seconds(&self) -> &GaugeVec {
        &self.cert_not_after_seconds
    }

    /// Publish the timestamp of an optional certificate field.
    ///
    /// A field that is absent or unparseable in an otherwise successful read removes only
    /// that series — keeping the previous scrape's expiry date would silently hide a
    /// certificate rotation.
    fn set_cert_timestamp(
        metric: &GaugeVec,
        raw: Option<&String>,
        variable: &'static str,
    ) {
        match raw {
            Some(value) => match parse_ssl_timestamp(value) {
                Ok(timestamp) => {
                    metric.with_label_values(&NO_LABELS).set(timestamp);
                }
                Err(e) => {
                    warn!(error = %e, value = %value, variable, "Failed to parse SSL certificate timestamp");
                    let _ = metric.remove_label_values(&NO_LABELS);
                }
            },
            None => {
                let _ = metric.remove_label_values(&NO_LABELS);
            }
        }
    }

    /// Collect SSL status metrics from `@@have_ssl` and the connection's `Ssl_*` status.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails for a reason other than the source being absent
    /// or unreadable.
    #[instrument(skip(self, pool), level = "debug", fields(sub_collector = "ssl_status"))]
    async fn collect_inner(&self, pool: &MySqlPool) -> Result<Collected> {
        // Both reads on one connection: the session values describe the connection that
        // runs them, and behind a router two pooled connections could reach two servers.
        let mut conn = pool.acquire().await?;

        let span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SELECT",
            db.statement = "SELECT @@have_ssl",
            otel.kind = "client"
        );
        // `YES` when the server accepts TLS, `DISABLED` when it was built with TLS but has
        // it switched off, `NO` without TLS support. `MySQL` 8.4 removed the variable; then
        // the server-wide answer is unknown, but the session values are still readable.
        let have_ssl = match sqlx::query_scalar::<_, String>("SELECT @@have_ssl")
            .fetch_one(&mut *conn)
            .instrument(span)
            .await
        {
            Ok(value) => Some(value),
            // Absent or denied: unknown, and the session read still runs. A fault returns.
            Err(e) => {
                let _skipped = self.unreadable(&e, "@@have_ssl")?;
                None
            }
        };
        let server_configured = have_ssl.as_deref().and_then(|value| {
            if value.eq_ignore_ascii_case("YES") {
                Some(1)
            } else if value.eq_ignore_ascii_case("NO") || value.eq_ignore_ascii_case("DISABLED") {
                Some(0)
            } else {
                None
            }
        });

        let span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SHOW STATUS",
            db.statement = "SHOW SESSION STATUS WHERE Variable_name IN (...)",
            otel.kind = "client"
        );
        // Session values: empty unless the connection running this query uses TLS.
        let query = "
            SHOW SESSION STATUS WHERE Variable_name IN (
                'Ssl_version',
                'Ssl_cipher',
                'Ssl_server_not_before',
                'Ssl_server_not_after'
            )
        ";
        let rows = match sqlx::query_as::<_, (String, String)>(query)
            .fetch_all(&mut *conn)
            .instrument(span)
            .await
        {
            Ok(rows) => rows,
            Err(e) => return self.unreadable(&e, "SHOW STATUS (Ssl_*)"),
        };

        let ssl_data: std::collections::HashMap<String, String> = rows.into_iter().collect();

        // Reset only after both reads succeeded, immediately before publishing.
        drop(conn);
        self.version_info.reset();
        match server_configured {
            Some(value) => self.server_configured.with_label_values(&NO_LABELS).set(value),
            None => {
                let _ = self.server_configured.remove_label_values(&NO_LABELS);
            }
        }

        // A plaintext or socket connection has no TLS session to describe: the version,
        // cipher and certificate dates are unknown, not zero, so their series go away.
        let Some(version) = ssl_data.get("Ssl_version").filter(|v| !v.is_empty()) else {
            let _ = self.cert_not_before_seconds.remove_label_values(&NO_LABELS);
            let _ = self.cert_not_after_seconds.remove_label_values(&NO_LABELS);
            if !self.plaintext_noted.swap(true, Ordering::Relaxed) {
                info!(
                    have_ssl = have_ssl.as_deref().unwrap_or("unknown"),
                    "collector.tls: the exporter's connection does not use TLS, so the TLS \
                     version, cipher and certificate dates are not published; use a DSN \
                     with ssl-mode=REQUIRED to collect them"
                );
            }
            return Ok(Collected::Fresh);
        };

        if let Some(cipher) = ssl_data.get("Ssl_cipher") {
            self.version_info
                .with_label_values(&[version, cipher])
                .set(1);
        }

        Self::set_cert_timestamp(
            &self.cert_not_before_seconds,
            ssl_data.get("Ssl_server_not_before"),
            "Ssl_server_not_before",
        );
        Self::set_cert_timestamp(
            &self.cert_not_after_seconds,
            ssl_data.get("Ssl_server_not_after"),
            "Ssl_server_not_after",
        );

        Ok(Collected::Fresh)
    }

    /// Settles a failed read: an absent or denied source skips, anything else is a fault.
    /// An unreadable TLS state is never evidence that TLS is off.
    fn unreadable(&self, e: &sqlx::Error, source: &'static str) -> Result<Collected> {
        match classify_query_error(e) {
            QueryFailure::Absent => {
                debug!(error = %e, source, "SSL status unavailable; skipping");
                Ok(Collected::Skipped)
            }
            QueryFailure::Denied => {
                self.denied.report(source, e);
                Ok(Collected::Skipped)
            }
            QueryFailure::Fault => Err(anyhow::anyhow!("{source}: {e}")),
        }
    }
}

impl Collector for SslStatusCollector {
    fn name(&self) -> &'static str {
        "ssl_status"
    }

    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.server_configured.clone()))?;
        registry.register(Box::new(self.version_info.clone()))?;
        registry.register(Box::new(self.cert_not_before_seconds.clone()))?;
        registry.register(Box::new(self.cert_not_after_seconds.clone()))?;
        Ok(())
    }

    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move { self.collect_inner(pool).await })
    }

    fn reset_metrics(&self) {
        self.server_configured.reset();
        self.version_info.reset();
        self.cert_not_before_seconds.reset();
        self.cert_not_after_seconds.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}

impl Default for SslStatusCollector {
    fn default() -> Self {
        Self::new()
    }
}
