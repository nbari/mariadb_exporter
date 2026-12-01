use crate::collectors::{
    Collected, Collector, NO_LABELS,
    util::{DeniedOnce, QueryFailure, classify_query_error},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{CounterVec, IntCounterVec, Opts, Registry};
use sqlx::MySqlPool;
use tracing::{debug, info_span, instrument};
use tracing_futures::Instrument as _;

/// The `le` buckets exported, as label and bound in seconds.
const BUCKETS: [(&str, f64); 3] = [("0.1", 0.1), ("1.0", 1.0), ("10.0", 10.0)];

/// A fully aggregated snapshot of the plugin's response-time histogram.
#[derive(Debug)]
struct Histogram {
    /// Cumulative count for each of [`BUCKETS`], `None` when the plugin has no bucket
    /// boundary at that bound: its buckets cannot say how many queries fell below it.
    buckets: [Option<u64>; 3],
    /// Every query, the `le="+Inf"` bucket and `_count`.
    count: u64,
    /// Total time in seconds, `None` when a counted row (the overflow row always) reports
    /// no readable total.
    sum: Option<f64>,
}

/// Query response time plugin metrics (opt-in; skipped if plugin not installed).
/// Exposes histogram-style buckets: le="0.1" (<=100ms), le="1.0" (<=1s), le="10.0" (<=10s),
/// le="+Inf". A bucket is published only where the plugin has a boundary at exactly that
/// bound, which `query_response_time_range_base = 10` (the default) gives for all three.
#[derive(Clone)]
#[allow(clippy::struct_field_names)]
pub struct QueryResponseTimeCollector {
    response_time_bucket: IntCounterVec,
    response_time_count: IntCounterVec,
    response_time_sum: CounterVec,
    denied: DeniedOnce,
}

impl Default for QueryResponseTimeCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryResponseTimeCollector {
    /// Creates a new `QueryResponseTimeCollector`
    ///
    /// # Panics
    ///
    /// Panics if metric creation fails (should never happen with valid metric names)
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        // Create histogram-style _bucket metric with le label
        let response_time_bucket = IntCounterVec::new(
            Opts::new(
                "mariadb_info_schema_query_response_time_seconds_bucket",
                "Cumulative counters for query response time histogram buckets",
            ),
            &["le"],
        )
        .expect("valid mariadb_info_schema_query_response_time_seconds_bucket metric");

        // `_count` and `_sum` are zero-label vectors so that an absent plugin can remove
        // them entirely; a bare counter can never be unregistered once published.
        let response_time_count = IntCounterVec::new(
            Opts::new(
                "mariadb_info_schema_query_response_time_seconds_count",
                "Total count of queries tracked",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_info_schema_query_response_time_seconds_count metric");

        let response_time_sum = CounterVec::new(
            Opts::new(
                "mariadb_info_schema_query_response_time_seconds_sum",
                "Total sum of query response times in seconds",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_info_schema_query_response_time_seconds_sum metric");

        Self {
            response_time_bucket,
            response_time_count,
            response_time_sum,
            denied: DeniedOnce::default(),
        }
    }

    /// Read the plugin table and publish the histogram.
    ///
    /// # Errors
    ///
    /// Returns an error when the feature probe or the data query fails for a reason other
    /// than the plugin being absent or unreadable.
    #[instrument(skip(self, pool), level = "debug", fields(sub_collector = "query_response_time"))]
    async fn collect_inner(&self, pool: &MySqlPool) -> Result<Collected> {
        // Confirm plugin table exists. A failing probe is a fault, not an absent plugin.
        let exists_span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SELECT",
            db.statement = "check QUERY_RESPONSE_TIME table",
            otel.kind = "client"
        );

        let has_table = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='information_schema' AND table_name='QUERY_RESPONSE_TIME'",
        )
        .fetch_one(pool)
        .instrument(exists_span)
        .await?
            > 0;

        if !has_table {
            debug!("query_response_time plugin not present; skipping collection");
            return Ok(Collected::Skipped);
        }

        // With query_response_time_stats off the table keeps its last counts but no longer
        // grows; serving them would claim no query has run since.
        match sqlx::query_scalar::<_, i64>("SELECT @@global.query_response_time_stats")
            .fetch_one(pool)
            .await
        {
            Ok(0) => {
                debug!("query_response_time_stats is off; skipping collection");
                return Ok(Collected::Skipped);
            }
            Ok(_) => {}
            Err(e) => match classify_query_error(&e) {
                // An older plugin without the switch always collects.
                QueryFailure::Absent => {}
                QueryFailure::Denied => {
                    self.denied.report("@@query_response_time_stats", &e);
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        }

        let span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SELECT",
            db.statement = "SELECT TIME, COUNT, TOTAL FROM information_schema.QUERY_RESPONSE_TIME",
            otel.kind = "client"
        );

        let rows = match sqlx::query_as::<_, (String, u64, String)>(
            "SELECT TIME, CAST(COUNT AS UNSIGNED), TOTAL FROM information_schema.QUERY_RESPONSE_TIME",
        )
        .fetch_all(pool)
        .instrument(span)
        .await
        {
            Ok(r) => r,
            Err(e) => match classify_query_error(&e) {
                QueryFailure::Absent => {
                    debug!(error = %e, "query_response_time table vanished; skipping");
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Denied => {
                    self.denied
                        .report("information_schema.QUERY_RESPONSE_TIME", &e);
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        };

        let histogram = Self::aggregate(&rows);
        self.publish(&histogram);

        debug!(
            "Query response time: processed {} raw buckets, total count={}, sum={:?}s",
            rows.len(),
            histogram.count,
            histogram.sum
        );

        Ok(Collected::Fresh)
    }

    /// Fold the plugin's raw `(TIME, COUNT, TOTAL)` rows into the exported cumulative
    /// histogram.
    ///
    /// `TIME` is each plugin bucket's upper bound in seconds and `TOTAL` the summed
    /// execution time of its queries. An exported bucket counts the plugin buckets whose
    /// bound is at most its own, which is exact only when a plugin bound equals it: with
    /// `query_response_time_range_base = 2` a query of 0.08 s lands in the plugin's 0.125 s
    /// bucket and cannot be placed below 0.1 s, so `le="0.1"` is not published.
    ///
    /// The plugin's buckets exclude their bound (a query of exactly 0.1 s, to the
    /// microsecond, lands in the next one), so `le` here is strictly below the bound; the
    /// labels stay as they are for the existing dashboards.
    ///
    /// The last row is the overflow bucket, `TOO LONG` in both columns: its queries count
    /// toward `+Inf` and `_count`, but report no time, so `_sum` is unknown while it holds
    /// any. Any other row whose `TIME` does not parse is skipped rather than guessed at.
    fn aggregate(rows: &[(String, u64, String)]) -> Histogram {
        let mut parsed: Vec<(f64, u64)> = Vec::with_capacity(rows.len());
        let mut count: u64 = 0;
        let mut sum = Some(0.0_f64);

        for (time_str, row_count, total_str) in rows {
            let time = time_str.trim();
            let Ok(time_secs) = time.parse::<f64>() else {
                if time.eq_ignore_ascii_case("TOO LONG") && *row_count > 0 {
                    count += row_count;
                    sum = None;
                }
                continue;
            };
            parsed.push((time_secs, *row_count));

            if *row_count == 0 {
                continue;
            }
            count += row_count;
            // The real time spent, not the bucket bound times the count.
            match total_str.trim().parse::<f64>() {
                Ok(total_secs) => sum = sum.map(|s| s + total_secs),
                Err(_) => sum = None,
            }
        }

        let buckets = BUCKETS.map(|(_, bound)| {
            let aligned = parsed
                .iter()
                .any(|(time, _)| (time - bound).abs() <= bound * 1e-9);
            aligned.then(|| {
                parsed
                    .iter()
                    .filter(|(time, _)| *time <= bound * (1.0 + 1e-9))
                    .map(|(_, n)| n)
                    .sum()
            })
        });

        Histogram { buckets, count, sum }
    }

    /// Publish a freshly aggregated histogram, replacing the previous snapshot.
    fn publish(&self, histogram: &Histogram) {
        self.response_time_bucket.reset();
        for ((label, _), value) in BUCKETS.iter().zip(histogram.buckets) {
            if let Some(value) = value {
                self.response_time_bucket
                    .with_label_values(&[*label])
                    .inc_by(value);
            }
        }
        self.response_time_bucket
            .with_label_values(&["+Inf"])
            .inc_by(histogram.count);

        self.response_time_count.reset();
        self.response_time_count
            .with_label_values(&NO_LABELS)
            .inc_by(histogram.count);
        self.response_time_sum.reset();
        if let Some(sum) = histogram.sum {
            self.response_time_sum
                .with_label_values(&NO_LABELS)
                .inc_by(sum);
        }
    }

    /// Get the bucket metric for registration.
    #[must_use]
    pub const fn response_time_bucket(&self) -> &IntCounterVec {
        &self.response_time_bucket
    }

    /// Get the count metric for registration.
    #[must_use]
    pub const fn response_time_count(&self) -> &IntCounterVec {
        &self.response_time_count
    }

    /// Get the sum metric for registration.
    #[must_use]
    pub const fn response_time_sum(&self) -> &CounterVec {
        &self.response_time_sum
    }
}

impl Collector for QueryResponseTimeCollector {
    fn name(&self) -> &'static str {
        "query_response_time"
    }

    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.response_time_bucket.clone()))?;
        registry.register(Box::new(self.response_time_count.clone()))?;
        registry.register(Box::new(self.response_time_sum.clone()))?;
        Ok(())
    }

    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move { self.collect_inner(pool).await })
    }

    /// An absent plugin must clear the bucket, count and sum together — a partial histogram
    /// is worse than no histogram.
    fn reset_metrics(&self) {
        self.response_time_bucket.reset();
        self.response_time_count.reset();
        self.response_time_sum.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}


#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn row(time: &str, count: u64, total: &str) -> (String, u64, String) {
        (time.to_string(), count, total.to_string())
    }

    /// The plugin's default layout, `query_response_time_range_base = 10`.
    fn base_ten(counts: [u64; 5], overflow: u64) -> Vec<(String, u64, String)> {
        let mut rows = vec![
            row("  0.010000", counts[0], "  0.020000"),
            row("  0.100000", counts[1], "  0.300000"),
            row("  1.000000", counts[2], "  2.000000"),
            row(" 10.000000", counts[3], " 30.000000"),
            row("100.000000", counts[4], "200.000000"),
        ];
        rows.push(row("TOO LONG", overflow, "TOO LONG"));
        rows
    }

    #[test]
    fn base_ten_buckets_are_cumulative() {
        let histogram = QueryResponseTimeCollector::aggregate(&base_ten([2, 3, 4, 5, 6], 0));

        assert_eq!(histogram.buckets, [Some(5), Some(9), Some(14)]);
        assert_eq!(histogram.count, 20);
        let sum = histogram.sum.unwrap();
        assert!((sum - 232.32).abs() < 1e-9, "sum = {sum}");
    }

    #[test]
    fn overflow_counts_toward_inf_and_makes_the_sum_unknown() {
        let histogram = QueryResponseTimeCollector::aggregate(&base_ten([1, 0, 0, 0, 0], 2));

        assert_eq!(histogram.count, 3);
        assert_eq!(histogram.buckets, [Some(1), Some(1), Some(1)]);
        assert!(histogram.sum.is_none(), "overflow queries report no time");
    }

    /// With base 2 there is no boundary at 0.1 s or 10 s: a 0.08 s query sits in the
    /// 0.125 s bucket, so `le="0.1"` cannot be stated and is left out.
    #[test]
    fn buckets_without_a_matching_boundary_are_not_published() {
        let histogram = QueryResponseTimeCollector::aggregate(&[
            row("  0.062500", 1, "  0.050000"),
            row("  0.125000", 1, "  0.080000"),
            row("  1.000000", 2, "  1.000000"),
            row("  8.000000", 0, "  0.000000"),
            row(" 16.000000", 1, " 12.000000"),
            row("TOO LONG", 0, "TOO LONG"),
        ]);

        assert_eq!(histogram.buckets, [None, Some(4), None]);
        assert_eq!(histogram.count, 5);
    }

    #[test]
    fn an_unreadable_total_makes_the_sum_unknown() {
        let histogram = QueryResponseTimeCollector::aggregate(&[
            row("  1.000000", 1, "garbage"),
            row("TOO LONG", 0, "TOO LONG"),
        ]);
        assert!(histogram.sum.is_none());
        assert_eq!(histogram.count, 1);
    }

    #[test]
    fn empty_rows_publish_zero_counts() {
        let histogram = QueryResponseTimeCollector::aggregate(&base_ten([0; 5], 0));
        assert_eq!(histogram.buckets, [Some(0), Some(0), Some(0)]);
        assert_eq!(histogram.count, 0);
        assert_eq!(histogram.sum, Some(0.0));
    }
}
