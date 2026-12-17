use crate::collectors::{
    Collected, Collector,
    util::{DeniedOnce, QueryFailure, classify_query_error},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{GaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use tracing::{debug, info_span, instrument};
use tracing_futures::Instrument as _;

/// How many columns are published: the ones closest to running out.
///
/// The bound is on the series, not on the work. The server has to read every table's
/// counter and every table's columns to rank them, as it does for the `schema` collector.
pub const MAX_COLUMNS: usize = 20;

const USED_RATIO: &str = "mariadb_info_schema_auto_increment_used_ratio";

/// One row of the query: schema, table, column, `DATA_TYPE`, whether the column is
/// unsigned, and `TABLES.AUTO_INCREMENT`, the value the next insert gets.
type ColumnRow = (String, String, String, String, i64, u64);

/// How close `AUTO_INCREMENT` columns are to the end of their type (opt-in).
///
/// When a column has handed out the largest value its type holds, every further insert
/// into the table fails (error 167, or 1467 for `BIGINT UNSIGNED`). Nothing else the
/// exporter publishes warns of that.
///
/// `SEQUENCE` objects are not covered. Their position is not in `information_schema`: it
/// has to be read from each sequence with a statement of its own, and what can be read
/// (`next_not_cached_value`) runs ahead of the values handed out by the sequence's cache.
#[derive(Clone)]
pub struct AutoIncrementCollector {
    used_ratio: GaugeVec,
    denied: DeniedOnce,
}

impl AutoIncrementCollector {
    /// Create a new `auto_increment` collector.
    ///
    /// # Panics
    ///
    /// Panics if metric names are invalid (should not occur with static names).
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let used_ratio = GaugeVec::new(
            Opts::new(
                USED_RATIO,
                "Share of the column type's range that AUTO_INCREMENT has used, for the \
                 columns closest to the end; at 1 the next insert fails",
            ),
            &["schema", "table", "column"],
        )
        .expect("valid mariadb_info_schema_auto_increment_used_ratio metric");

        Self {
            used_ratio,
            denied: DeniedOnce::default(),
        }
    }

    /// The used-ratio gauge, for tests that seed or read series.
    #[must_use]
    pub const fn used_ratio(&self) -> &GaugeVec {
        &self.used_ratio
    }

    #[instrument(skip(self, pool), level = "debug")]
    async fn collect_inner(&self, pool: &MySqlPool) -> Result<Collected> {
        let system_schemas = crate::collectors::util::SYSTEM_SCHEMAS
            .iter()
            .map(|schema| format!("'{schema}'"))
            .collect::<Vec<_>>()
            .join(",");

        // `--exclude-databases` names are user input, so they are bound, never formatted
        // into the statement; only the placeholders are. They are compared as bytes: the
        // option is exact and case-sensitive, while the column's collation is not.
        let placeholders = crate::collectors::util::excluded_databases_placeholders();
        let user_excluded = if placeholders.is_empty() {
            String::new()
        } else {
            format!(" AND CAST(t.TABLE_SCHEMA AS BINARY) NOT IN ({placeholders})")
        };

        // `TABLES.AUTO_INCREMENT` is NULL for a table without such a column, for a view,
        // for a sequence and for a table the server cannot open (a MERGE table whose
        // underlying table is gone, say), and 0 for a MERGE table, whose counters are
        // those of the tables under it. Neither is a position: such tables get no series.
        // The type that bounds the counter is in `COLUMNS`. A table has at most one
        // auto-increment column, so the join yields one row per table, as long as the
        // names are compared as bytes: under the collation of these columns `Orders` and
        // `orders`, or `cafe` and `café`, are one name, and each of two such tables was
        // joined to the other's column, with the wrong type for its counter.
        //
        // The ranking: columns without a value left first, by an exact comparison of the
        // counter with the last value of the type; then by the share used. The share is a
        // DOUBLE, so that it is not cut to four decimals and so that a counter of 0 cannot
        // fail an unsigned subtraction, and a DOUBLE cannot tell a `BIGINT` column with
        // one value left from one with none: without the first key, twenty such columns
        // could take the twenty places of an exhausted one. The published ratio is
        // computed from the counter itself, in `used_ratio`.
        let query = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, DATA_TYPE, is_unsigned, next_value
             FROM (SELECT t.TABLE_SCHEMA, t.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE,
                          CAST(c.COLUMN_TYPE LIKE '%unsigned%' AS SIGNED) AS is_unsigned,
                          CAST(t.AUTO_INCREMENT AS UNSIGNED) AS next_value,
                          CASE
                            WHEN c.COLUMN_TYPE LIKE '%unsigned%' THEN
                              CASE c.DATA_TYPE
                                WHEN 'tinyint' THEN 255
                                WHEN 'smallint' THEN 65535
                                WHEN 'mediumint' THEN 16777215
                                WHEN 'int' THEN 4294967295
                                ELSE 18446744073709551614
                              END
                            ELSE
                              CASE c.DATA_TYPE
                                WHEN 'tinyint' THEN 127
                                WHEN 'smallint' THEN 32767
                                WHEN 'mediumint' THEN 8388607
                                WHEN 'int' THEN 2147483647
                                ELSE 9223372036854775807
                              END
                          END AS last_value
                   FROM information_schema.TABLES t
                   JOIN information_schema.COLUMNS c
                     ON BINARY c.TABLE_SCHEMA = BINARY t.TABLE_SCHEMA
                    AND BINARY c.TABLE_NAME = BINARY t.TABLE_NAME
                   WHERE t.TABLE_SCHEMA NOT IN ({system_schemas}){user_excluded}
                     AND t.AUTO_INCREMENT IS NOT NULL
                     AND t.AUTO_INCREMENT > 0
                     AND c.EXTRA LIKE '%auto_increment%'
                     AND c.DATA_TYPE IN ('tinyint', 'smallint', 'mediumint', 'int', 'bigint')
                  ) counters
             ORDER BY next_value > last_value DESC,
                      (next_value - 1e0) / last_value DESC,
                      BINARY TABLE_SCHEMA, BINARY TABLE_NAME
             LIMIT {MAX_COLUMNS}"
        );

        let mut statement = sqlx::query_as::<_, ColumnRow>(sqlx::AssertSqlSafe(query));
        for schema in crate::collectors::util::get_excluded_databases() {
            statement = statement.bind(schema.as_str());
        }

        let span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SELECT",
            db.statement = "SELECT auto-increment columns closest to the end of their type",
            otel.kind = "client"
        );
        let rows = match statement.fetch_all(pool).instrument(span).await {
            Ok(rows) => rows,
            Err(e) => match classify_query_error(&e) {
                QueryFailure::Absent => {
                    debug!(error = %e, "information_schema unavailable; skipping");
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Denied => {
                    self.denied.report("information_schema.TABLES", &e);
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        };

        debug!("auto_increment collector found {} columns", rows.len());
        self.publish(&rows);
        Ok(Collected::Fresh)
    }

    /// Replace the published snapshot with `rows`.
    ///
    /// Called only after the query succeeded: a query error must not destroy the last
    /// good snapshot, while a successful result, an empty one included, is the new truth
    /// and drops the columns that left the list.
    fn publish(&self, rows: &[ColumnRow]) {
        self.used_ratio.reset();
        for (schema, table, column, data_type, is_unsigned, next_value) in rows {
            // A type the query does not ask for has no known range: publish nothing for
            // it, not a guess.
            let Some(ratio) = used_ratio(data_type, *is_unsigned != 0, *next_value) else {
                debug!(%schema, %table, %column, %data_type, "unknown auto-increment type");
                continue;
            };
            self.used_ratio
                .with_label_values(&[schema.as_str(), table.as_str(), column.as_str()])
                .set(ratio);
        }
    }
}

/// The largest value an `AUTO_INCREMENT` column of this type hands out.
///
/// `BIGINT UNSIGNED` stops one short of what the type holds: on `MariaDB` 11.4 the insert
/// after 18446744073709551614 fails with error 1467 and the counter reads 2^64 - 1. A
/// double cannot tell the two apart, so this is for the record, not for the ratio.
fn last_value(data_type: &str, unsigned: bool) -> Option<u64> {
    let max = match (data_type, unsigned) {
        ("tinyint", false) => 127,
        ("tinyint", true) => 255,
        ("smallint", false) => 32_767,
        ("smallint", true) => 65_535,
        ("mediumint", false) => 8_388_607,
        ("mediumint", true) => 16_777_215,
        ("int", false) => 2_147_483_647,
        ("int", true) => 4_294_967_295,
        ("bigint", false) => 9_223_372_036_854_775_807,
        ("bigint", true) => 18_446_744_073_709_551_614,
        _ => return None,
    };
    Some(max)
}

/// The largest double below 1.
const JUST_BELOW_ONE: f64 = 1.0 - f64::EPSILON / 2.0;

/// The share of the type's range that is used when the next insert gets `next_value`.
///
/// The counter starts at 1, so `next_value - 1` values are gone, and at `last value + 1`
/// none is left. Values below 1 are never handed out, so the range counted is 1 to the
/// last value.
///
/// 1 is kept for a column without a value left. A double cannot follow a `BIGINT` counter
/// near its end: the division already gives 1 some thousand values before it, while
/// inserts still succeed. Such a column reads the largest double below 1 instead.
#[allow(clippy::cast_precision_loss)]
fn used_ratio(data_type: &str, unsigned: bool, next_value: u64) -> Option<f64> {
    let last = last_value(data_type, unsigned)?;
    let used = next_value.saturating_sub(1).min(last);
    let ratio = used as f64 / last as f64;
    if used < last {
        Some(ratio.min(JUST_BELOW_ONE))
    } else {
        Some(ratio)
    }
}

impl Default for AutoIncrementCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for AutoIncrementCollector {
    fn name(&self) -> &'static str {
        "auto_increment"
    }

    #[instrument(
        skip(self, registry),
        level = "info",
        err,
        fields(collector = "auto_increment")
    )]
    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.used_ratio.clone()))?;
        Ok(())
    }

    #[instrument(skip(self, pool), level = "info", err, fields(collector = "auto_increment", otel.kind = "internal"))]
    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move { self.collect_inner(pool).await })
    }

    fn reset_metrics(&self) {
        self.used_ratio.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::published_samples;

    fn row(table: &str, data_type: &str, unsigned: bool, next_value: u64) -> ColumnRow {
        (
            "app".to_string(),
            table.to_string(),
            "id".to_string(),
            data_type.to_string(),
            i64::from(unsigned),
            next_value,
        )
    }

    fn published(collector: &AutoIncrementCollector, table: &str) -> f64 {
        collector
            .used_ratio
            .with_label_values(&["app", table, "id"])
            .get()
    }

    #[test]
    fn collector_is_named_and_opt_in() {
        let collector = AutoIncrementCollector::new();
        assert_eq!(collector.name(), "auto_increment");
        assert!(!collector.enabled_by_default());
    }

    /// The counter of an exhausted column reads one past the last value, except for
    /// `BIGINT UNSIGNED`, where it reads 2^64 - 1 (measured on `MariaDB` 11.4).
    #[test]
    fn an_exhausted_column_of_every_type_reads_one() {
        for (data_type, unsigned, exhausted) in [
            ("tinyint", false, 128),
            ("tinyint", true, 256),
            ("smallint", false, 32_768),
            ("smallint", true, 65_536),
            ("mediumint", false, 8_388_608),
            ("mediumint", true, 16_777_216),
            ("int", false, 2_147_483_648),
            ("int", true, 4_294_967_296),
            ("bigint", false, 9_223_372_036_854_775_808),
            ("bigint", true, u64::MAX),
        ] {
            assert_eq!(
                used_ratio(data_type, unsigned, exhausted),
                Some(1.0),
                "{data_type} unsigned={unsigned}"
            );
            // One value left is not exhausted, also where a double cannot tell.
            let ratio = used_ratio(data_type, unsigned, exhausted - 1);
            assert!(
                ratio.is_some_and(|ratio| ratio < 1.0 && ratio > 0.99),
                "{data_type} unsigned={unsigned} with one value left: {ratio:?}"
            );
        }
    }

    #[test]
    fn the_ratio_follows_the_counter() {
        // Nothing inserted yet: the next insert gets 1.
        assert_eq!(used_ratio("int", false, 1), Some(0.0));
        // A counter of 0 does not occur; it must not wrap.
        assert_eq!(used_ratio("int", false, 0), Some(0.0));
        assert_eq!(used_ratio("tinyint", true, 52), Some(0.2));
        assert_eq!(used_ratio("tinyint", false, 64), Some(63.0 / 127.0));
        // Signed and unsigned differ by the range, not by the counter.
        let signed = used_ratio("int", false, 2_000_000_001);
        let unsigned = used_ratio("int", true, 2_000_000_001);
        assert!(signed.is_some_and(|ratio| ratio > 0.93 && ratio < 0.94));
        assert!(unsigned.is_some_and(|ratio| ratio > 0.46 && ratio < 0.47));
        // A counter past the end is still 1, not more.
        assert_eq!(used_ratio("tinyint", false, 4_000), Some(1.0));
        // A hundred values before the end of a BIGINT the division gives 1, and the
        // column is not exhausted.
        for (unsigned, last) in [(false, 9_223_372_036_854_775_807), (true, u64::MAX - 1)] {
            let ratio = used_ratio("bigint", unsigned, last - 100);
            assert!(
                ratio.is_some_and(|ratio| ratio < 1.0 && ratio > 0.999_999),
                "{ratio:?}"
            );
        }
    }

    #[test]
    fn a_type_without_a_known_range_publishes_nothing() {
        assert_eq!(used_ratio("double", false, 3), None);
        assert_eq!(used_ratio("INT", false, 3), None);

        let collector = AutoIncrementCollector::new();
        collector.publish(&[row("floating", "double", false, 3), row("plain", "int", false, 1)]);
        assert_eq!(published_samples(&collector.used_ratio), 1);
    }

    #[test]
    fn a_new_snapshot_drops_columns_that_left_it() {
        let collector = AutoIncrementCollector::new();
        collector.publish(&[
            row("orders", "int", true, 4_294_967_296),
            row("events", "tinyint", true, 52),
        ]);
        assert_eq!(published_samples(&collector.used_ratio), 2);
        assert!((published(&collector, "orders") - 1.0).abs() < f64::EPSILON);

        collector.publish(&[row("events", "tinyint", true, 103)]);
        assert_eq!(published_samples(&collector.used_ratio), 1);
        assert!((published(&collector, "events") - 0.4).abs() < f64::EPSILON);

        // No table with such a column is a result too, not a reason to keep old series.
        collector.publish(&[]);
        assert_eq!(published_samples(&collector.used_ratio), 0);
    }

    #[test]
    fn reset_removes_every_series() {
        let collector = AutoIncrementCollector::new();
        collector.publish(&[row("orders", "int", false, 10)]);
        Collector::reset_metrics(&collector);
        assert_eq!(published_samples(&collector.used_ratio), 0);
    }
}
