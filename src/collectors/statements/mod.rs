use crate::collectors::{
    Collected, Collector, NO_LABELS,
    util::{DeniedOnce, PICO_TO_SECONDS, QueryFailure, classify_query_error},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{GaugeVec, IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use tracing::{debug, info_span, instrument};
use tracing_futures::Instrument as _;

/// Statements summary from `performance_schema` (opt-in, lightweight aggregate).
#[derive(Clone)]
pub struct StatementsCollector {
    digest_total: IntGaugeVec,
    digest_errors: IntGaugeVec,
    digest_warnings: IntGaugeVec,
    digest_rows_examined: IntGaugeVec,
    digest_rows_sent: IntGaugeVec,
    digest_latency_seconds: GaugeVec,
    top_digest_latencies: GaugeVec,
    top_digest_info: IntGaugeVec,
    denied: DeniedOnce,
}

/// Longest `digest_text` label published, in characters. `DIGEST_TEXT` can run to
/// `performance_schema_max_digest_length` (1024 bytes by default); the start of the
/// normalized statement is enough to recognise it.
const DIGEST_TEXT_LABEL_CHARS: usize = 120;

impl StatementsCollector {
    #[must_use]
    #[allow(clippy::expect_used)]
    /// Create a new statements collector.
    ///
    /// # Panics
    ///
    /// Panics if metric names are invalid (should not occur with static names).
    pub fn new() -> Self {
        // Zero-label vectors so an unavailable performance_schema removes every statement
        // series instead of freezing the last observed totals.
        let g = |name: &str, help: &str| {
            IntGaugeVec::new(Opts::new(name, help), &NO_LABELS).expect("valid statement metric")
        };

        // Labelled by the digest hash, not the statement text: the text can be a kilobyte
        // long, and every statement that enters the top 5 starts a new series.
        let top_digest_latencies = GaugeVec::new(
            Opts::new(
                "mariadb_perf_schema_digest_latency_seconds",
                "Top statement digests by total latency (seconds), by digest hash",
            ),
            &["digest", "schema"],
        )
        .expect("valid mariadb_perf_schema_digest_latency_seconds metric");

        let top_digest_info = IntGaugeVec::new(
            Opts::new(
                "mariadb_perf_schema_digest_info",
                "Normalized statement text of each top digest, truncated (always 1)",
            ),
            &["digest", "schema", "digest_text"],
        )
        .expect("valid mariadb_perf_schema_digest_info metric");

        Self {
            digest_total: g(
                "mariadb_perf_schema_digest_total",
                "Total statements counted in performance_schema digests",
            ),
            digest_errors: g(
                "mariadb_perf_schema_digest_errors_total",
                "Total errors across statement digests",
            ),
            digest_warnings: g(
                "mariadb_perf_schema_digest_warnings_total",
                "Total warnings across statement digests",
            ),
            digest_rows_examined: g(
                "mariadb_perf_schema_digest_rows_examined_total",
                "Total rows examined across statement digests",
            ),
            digest_rows_sent: g(
                "mariadb_perf_schema_digest_rows_sent_total",
                "Total rows sent across statement digests",
            ),
            digest_latency_seconds: GaugeVec::new(
                Opts::new(
                    "mariadb_perf_schema_digest_latency_seconds_total",
                    "Total latency across statement digests in picoseconds converted to seconds",
                ),
                &NO_LABELS,
            )
            .expect("valid mariadb_perf_schema_digest_latency_seconds_total metric"),
            top_digest_latencies,
            top_digest_info,
            denied: DeniedOnce::default(),
        }
    }
}

impl Default for StatementsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for StatementsCollector {
    fn name(&self) -> &'static str {
        "statements"
    }

    #[instrument(
        skip(self, registry),
        level = "info",
        err,
        fields(collector = "statements")
    )]
    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.digest_total.clone()))?;
        registry.register(Box::new(self.digest_errors.clone()))?;
        registry.register(Box::new(self.digest_warnings.clone()))?;
        registry.register(Box::new(self.digest_rows_examined.clone()))?;
        registry.register(Box::new(self.digest_rows_sent.clone()))?;
        registry.register(Box::new(self.digest_latency_seconds.clone()))?;
        registry.register(Box::new(self.top_digest_latencies.clone()))?;
        registry.register(Box::new(self.top_digest_info.clone()))?;
        Ok(())
    }

    #[instrument(skip(self, pool), level = "info", err, fields(collector = "statements", otel.kind = "internal"))]
    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move {
            // Confirm table exists (Performance Schema might be off). A failing probe is a
            // fault, not an absent table — it must not be laundered into a skip.
            let exists_span = info_span!(
                "db.query",
                db.system = "mysql",
                db.operation = "SELECT",
                db.statement = "check events_statements_summary_by_digest table",
                otel.kind = "client"
            );

            let has_table = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='performance_schema' AND table_name='events_statements_summary_by_digest'",
            )
            .fetch_one(pool)
            .instrument(exists_span)
            .await?
                > 0;

            if !has_table {
                debug!("events_statements_summary_by_digest not available; skipping collection");
                return Ok(Collected::Skipped);
            }

            // With `global_instrumentation` or `statements_digest` off the digest table is
            // no longer updated: its sums would be served as current while frozen.
            if let Some(skipped) = crate::collectors::util::performance_schema_source_gate(
                pool,
                &self.denied,
                &["global_instrumentation", "statements_digest"],
                &[],
            )
            .await?
            {
                return Ok(skipped);
            }

            // A digest table with no room (`performance_schema_digests_size = 0`) records
            // nothing although both consumers are on; its sums would read as zero activity.
            // -1 means sized automatically.
            match sqlx::query_scalar::<_, i64>("SELECT @@performance_schema_digests_size")
                .fetch_one(pool)
                .await
            {
                Ok(0) => {
                    debug!("performance_schema_digests_size is 0; skipping collection");
                    return Ok(Collected::Skipped);
                }
                Ok(_) => {}
                Err(e) => match classify_query_error(&e) {
                    QueryFailure::Absent => {}
                    QueryFailure::Denied => {
                        self.denied.report("@@performance_schema_digests_size", &e);
                        return Ok(Collected::Skipped);
                    }
                    QueryFailure::Fault => return Err(e.into()),
                },
            }

            // Aggregate totals
            let totals_span = info_span!(
                "db.query",
                db.system = "mysql",
                db.operation = "SELECT",
                db.statement = "aggregate statement digests",
                otel.kind = "client"
            );

            let totals = match sqlx::query_as::<_, (u64, u64, u64, u64, u64, u64)>(
                "SELECT
                    CAST(COALESCE(SUM(COUNT_STAR),0) AS UNSIGNED) as total,
                    CAST(COALESCE(SUM(SUM_ERRORS),0) AS UNSIGNED) as errors,
                    CAST(COALESCE(SUM(SUM_WARNINGS),0) AS UNSIGNED) as warnings,
                    CAST(COALESCE(SUM(SUM_ROWS_EXAMINED),0) AS UNSIGNED) as rows_examined,
                    CAST(COALESCE(SUM(SUM_ROWS_SENT),0) AS UNSIGNED) as rows_sent,
                    CAST(COALESCE(SUM(SUM_TIMER_WAIT),0) AS UNSIGNED) as latency_ps
                FROM performance_schema.events_statements_summary_by_digest",
            )
            .fetch_one(pool)
            .instrument(totals_span)
            .await
            {
                Ok(t) => t,
                Err(e) => match classify_query_error(&e) {
                    QueryFailure::Absent => {
                        debug!(error = %e, "statement digest table unavailable; skipping");
                        return Ok(Collected::Skipped);
                    }
                    QueryFailure::Denied => {
                        self.denied
                            .report("performance_schema.events_statements_summary_by_digest", &e);
                        return Ok(Collected::Skipped);
                    }
                    QueryFailure::Fault => return Err(e.into()),
                },
            };

            // Top digests by latency (limit 5 to keep cardinality sane)
            let top_span = info_span!(
                "db.query",
                db.system = "mysql",
                db.operation = "SELECT",
                db.statement = "top digest latencies",
                otel.kind = "client"
            );

            // `--exclude-databases` keeps excluded schemas out of the `schema` label. Digests
            // without a default schema have a NULL `SCHEMA_NAME` and are kept. The names are
            // bound; only the placeholders are formatted into the statement.
            let placeholders = crate::collectors::util::excluded_databases_placeholders();
            let user_excluded = if placeholders.is_empty() {
                String::new()
            } else {
                // Compared as bytes: the exclusion is exact and case-sensitive.
                format!(
                    " WHERE SCHEMA_NAME IS NULL OR CAST(SCHEMA_NAME AS BINARY) NOT IN ({placeholders})"
                )
            };
            let query = format!(
                "SELECT DIGEST, DIGEST_TEXT, SCHEMA_NAME, CAST(SUM_TIMER_WAIT AS UNSIGNED)
                 FROM performance_schema.events_statements_summary_by_digest{user_excluded}
                 ORDER BY SUM_TIMER_WAIT DESC
                 LIMIT 5"
            );
            let mut statement = sqlx::query_as::<
                _,
                (Option<String>, Option<String>, Option<String>, u64),
            >(sqlx::AssertSqlSafe(query));
            for schema in crate::collectors::util::get_excluded_databases() {
                statement = statement.bind(schema.as_str());
            }

            let rows = match statement
            .fetch_all(pool)
            .instrument(top_span)
            .await
            {
                Ok(r) => r,
                Err(e) => match classify_query_error(&e) {
                    QueryFailure::Absent => {
                        debug!(error = %e, "statement digest table unavailable; skipping");
                        return Ok(Collected::Skipped);
                    }
                    QueryFailure::Denied => {
                        self.denied
                            .report("performance_schema.events_statements_summary_by_digest", &e);
                        return Ok(Collected::Skipped);
                    }
                    QueryFailure::Fault => return Err(e.into()),
                },
            };

            // Every fallible read has succeeded: publish the whole snapshot atomically so a
            // partial statement surface is never exposed.
            #[allow(clippy::cast_precision_loss)]
            let latency_seconds = (totals.5 as f64) / PICO_TO_SECONDS;

            #[allow(clippy::cast_possible_wrap)]
            {
                self.digest_total
                    .with_label_values(&NO_LABELS)
                    .set(totals.0 as i64);
                self.digest_errors
                    .with_label_values(&NO_LABELS)
                    .set(totals.1 as i64);
                self.digest_warnings
                    .with_label_values(&NO_LABELS)
                    .set(totals.2 as i64);
                self.digest_rows_examined
                    .with_label_values(&NO_LABELS)
                    .set(totals.3 as i64);
                self.digest_rows_sent
                    .with_label_values(&NO_LABELS)
                    .set(totals.4 as i64);
                self.digest_latency_seconds
                    .with_label_values(&NO_LABELS)
                    .set(latency_seconds);
            }

            // Reset after the reads succeeded and immediately before publishing, so digests
            // that dropped out of the top-5 disappear without an error ever clearing them.
            self.top_digest_latencies.reset();
            self.top_digest_info.reset();

            for (digest, text, schema, latency_ps) in rows {
                // A NULL digest is the row that collects statements once the digest table
                // is full.
                let digest_label = digest.unwrap_or_else(|| "unknown".to_string());
                let schema_label = schema.unwrap_or_else(|| "unknown".to_string());
                #[allow(clippy::cast_precision_loss)]
                let latency_seconds = (latency_ps as f64) / PICO_TO_SECONDS;
                self.top_digest_latencies
                    .with_label_values(&[digest_label.as_str(), schema_label.as_str()])
                    .set(latency_seconds);
                let text_label: String = text
                    .unwrap_or_default()
                    .chars()
                    .take(DIGEST_TEXT_LABEL_CHARS)
                    .collect();
                self.top_digest_info
                    .with_label_values(&[
                        digest_label.as_str(),
                        schema_label.as_str(),
                        text_label.as_str(),
                    ])
                    .set(1);
            }

            Ok(Collected::Fresh)
        })
    }

    /// An unavailable statement digest source clears all seven statement families together.
    fn reset_metrics(&self) {
        self.digest_total.reset();
        self.digest_errors.reset();
        self.digest_warnings.reset();
        self.digest_rows_examined.reset();
        self.digest_rows_sent.reset();
        self.digest_latency_seconds.reset();
        self.top_digest_latencies.reset();
        self.top_digest_info.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}
