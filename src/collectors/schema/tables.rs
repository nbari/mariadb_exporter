use crate::collectors::{
    Collected, Collector,
    util::{DeniedOnce, QueryFailure, classify_query_error},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use tracing::{debug, info_span, instrument};
use tracing_futures::Instrument as _;

/// Table metrics collector for schema information.
#[derive(Clone)]
pub struct TablesCollector {
    table_size_bytes: IntGaugeVec,
    table_rows: IntGaugeVec,
    table_data_free_bytes: IntGaugeVec,
    denied: DeniedOnce,
}

/// One row of the table query: schema, table, data+index bytes, estimated rows, and
/// `DATA_FREE`, which is `None` where the server reports `NULL`.
type TableRow = (String, String, u64, u64, Option<u64>);

impl TablesCollector {
    #[must_use]
    #[allow(clippy::expect_used)]
    /// Create a new tables collector.
    ///
    /// # Panics
    ///
    /// Panics if metric names are invalid (should not occur with static names).
    pub fn new() -> Self {
        let table_size_bytes = IntGaugeVec::new(
            Opts::new(
                "mariadb_info_schema_table_size_bytes",
                "Approximate table size (data+index) in bytes",
            ),
            &["schema", "table"],
        )
        .expect("valid mariadb_info_schema_table_size_bytes metric");

        let table_rows = IntGaugeVec::new(
            Opts::new(
                "mariadb_info_schema_table_rows",
                "Approximate row count per table",
            ),
            &["schema", "table"],
        )
        .expect("valid mariadb_info_schema_table_rows metric");

        // Help text states the limits measured on MariaDB 11.4: after half the rows of a
        // one-page InnoDB table were deleted, DATA_FREE stayed 0.
        let table_data_free_bytes = IntGaugeVec::new(
            Opts::new(
                "mariadb_info_schema_table_data_free_bytes",
                "Allocated but unused bytes (DATA_FREE). Coarse: InnoDB counts free extents \
                 of the tablespace, not free space inside pages",
            ),
            &["schema", "table"],
        )
        .expect("valid mariadb_info_schema_table_data_free_bytes metric");

        Self {
            table_size_bytes,
            table_rows,
            table_data_free_bytes,
            denied: DeniedOnce::default(),
        }
    }

    /// Collect table size, row count and free space metrics.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails for a reason other than the source
    /// being absent or unreadable.
    #[instrument(skip(self, pool), level = "debug", fields(sub_collector = "tables"))]
    async fn collect_inner(&self, pool: &MySqlPool) -> Result<Collected> {
        // Build exclusion list from constant
        let excluded = crate::collectors::util::SYSTEM_SCHEMAS
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(",");

        // Limit to avoid runaway cardinality: sample up to 20 largest tables. Views have no
        // data or index length, and leaving them out spares the server opening each view
        // definition.
        let span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SELECT",
            db.statement = "SELECT schema/table sizes",
            otel.kind = "client"
        );

        // `--exclude-databases` names are user input, so they are bound, never formatted
        // into the statement; only the placeholders are.
        let placeholders = crate::collectors::util::excluded_databases_placeholders();
        let user_excluded = if placeholders.is_empty() {
            String::new()
        } else {
            // Compared as bytes: `--exclude-databases` is exact and case-sensitive, while
            // the column's collation would also match a schema differing only in case.
            format!(" AND CAST(TABLE_SCHEMA AS BINARY) NOT IN ({placeholders})")
        };

        let query = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME,
                    CAST(COALESCE(DATA_LENGTH,0) + COALESCE(INDEX_LENGTH,0) AS UNSIGNED) AS size_bytes,
                    CAST(COALESCE(TABLE_ROWS,0) AS UNSIGNED) as rows_est,
                    CAST(DATA_FREE AS UNSIGNED) AS data_free
             FROM information_schema.tables
             WHERE TABLE_SCHEMA NOT IN ({excluded}){user_excluded}
               AND TABLE_TYPE <> 'VIEW'
             ORDER BY size_bytes DESC
             LIMIT 20"
        );

        let mut statement = sqlx::query_as::<_, TableRow>(sqlx::AssertSqlSafe(query));
        for schema in crate::collectors::util::get_excluded_databases() {
            statement = statement.bind(schema.as_str());
        }

        let rows = match statement
            .fetch_all(pool)
            .instrument(span)
            .await
        {
            Ok(r) => r,
            Err(e) => match classify_query_error(&e) {
                QueryFailure::Absent => {
                    debug!(error = %e, "information_schema.tables unavailable; skipping");
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Denied => {
                    self.denied.report("information_schema.tables", &e);
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        };

        debug!("Schema collector found {} tables", rows.len());

        self.publish(&rows);

        Ok(Collected::Fresh)
    }

    /// Replace the published snapshot with `rows`.
    ///
    /// Called only after the query succeeded: a query error must never destroy the last
    /// good snapshot, while a successful empty result is a fresh empty snapshot that
    /// legitimately clears vanished tables.
    fn publish(&self, rows: &[TableRow]) {
        self.table_size_bytes.reset();
        self.table_rows.reset();
        self.table_data_free_bytes.reset();

        for (schema, table, size_bytes, rows_est, data_free) in rows {
            debug!(
                "Setting metrics for {schema}.{table}: size={size_bytes}, rows={rows_est}, \
                 data_free={data_free:?}"
            );
            let labels = [schema.as_str(), table.as_str()];

            self.table_size_bytes
                .with_label_values(&labels)
                .set(saturating_i64(*size_bytes));
            self.table_rows
                .with_label_values(&labels)
                .set(saturating_i64(*rows_est));
            // NULL means the server has no figure for this table; a zero would claim
            // that nothing is free.
            if let Some(data_free) = data_free {
                self.table_data_free_bytes
                    .with_label_values(&labels)
                    .set(saturating_i64(*data_free));
            }
        }
    }

    /// Get the table size metric for registration.
    #[must_use]
    pub const fn table_size_bytes(&self) -> &IntGaugeVec {
        &self.table_size_bytes
    }

    /// Get the table rows metric for registration.
    #[must_use]
    pub const fn table_rows(&self) -> &IntGaugeVec {
        &self.table_rows
    }

    /// Get the table free space metric for registration.
    #[must_use]
    pub const fn table_data_free_bytes(&self) -> &IntGaugeVec {
        &self.table_data_free_bytes
    }
}

/// `BIGINT UNSIGNED` as a gauge value; nothing a server reports reaches `i64::MAX` bytes.
fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl Collector for TablesCollector {
    fn name(&self) -> &'static str {
        "tables"
    }

    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.table_size_bytes.clone()))?;
        registry.register(Box::new(self.table_rows.clone()))?;
        registry.register(Box::new(self.table_data_free_bytes.clone()))?;
        Ok(())
    }

    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move { self.collect_inner(pool).await })
    }

    fn reset_metrics(&self) {
        self.table_size_bytes.reset();
        self.table_rows.reset();
        self.table_data_free_bytes.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}

impl Default for TablesCollector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(gauge: &IntGaugeVec, schema: &str, table: &str) -> Option<i64> {
        gauge
            .get_metric_with_label_values(&[schema, table])
            .ok()
            .map(|g| g.get())
    }

    fn series(registry: &Registry, family: &str) -> usize {
        registry
            .gather()
            .iter()
            .filter(|f| f.name() == family)
            .map(|f| f.get_metric().len())
            .sum()
    }

    /// `DATA_FREE` is nullable. A table without a figure keeps its size and row series
    /// and gets no free-space series: a zero would state that nothing is free.
    #[test]
    fn null_data_free_publishes_no_series() -> Result<()> {
        let collector = TablesCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry)?;

        collector.publish(&[
            ("app".into(), "with_figure".into(), 4096, 10, Some(1024)),
            ("app".into(), "zero_free".into(), 4096, 10, Some(0)),
            ("app".into(), "no_figure".into(), 8192, 20, None),
        ]);

        assert_eq!(series(&registry, "mariadb_info_schema_table_size_bytes"), 3);
        assert_eq!(series(&registry, "mariadb_info_schema_table_rows"), 3);
        assert_eq!(
            series(&registry, "mariadb_info_schema_table_data_free_bytes"),
            2,
            "NULL must be absent, and a reported 0 must be published"
        );
        assert_eq!(
            value(&collector.table_data_free_bytes, "app", "with_figure"),
            Some(1024)
        );
        assert_eq!(
            value(&collector.table_data_free_bytes, "app", "zero_free"),
            Some(0)
        );
        Ok(())
    }

    /// A table that left the snapshot, or whose figure became NULL, loses its series.
    #[test]
    fn a_new_snapshot_drops_free_space_series_that_left_it() -> Result<()> {
        let collector = TablesCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry)?;

        collector.publish(&[
            ("app".into(), "dropped".into(), 4096, 10, Some(1024)),
            ("app".into(), "figure_lost".into(), 4096, 10, Some(2048)),
        ]);
        assert_eq!(
            series(&registry, "mariadb_info_schema_table_data_free_bytes"),
            2
        );

        collector.publish(&[("app".into(), "figure_lost".into(), 4096, 10, None)]);
        assert_eq!(
            series(&registry, "mariadb_info_schema_table_data_free_bytes"),
            0
        );

        collector.publish(&[]);
        assert_eq!(series(&registry, "mariadb_info_schema_table_size_bytes"), 0);
        Ok(())
    }

    #[test]
    fn unsigned_values_saturate_instead_of_wrapping() {
        assert_eq!(saturating_i64(0), 0);
        assert_eq!(saturating_i64(u64::MAX), i64::MAX);
    }
}
