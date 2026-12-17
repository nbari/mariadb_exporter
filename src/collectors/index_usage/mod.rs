use crate::collectors::{
    Collected, Collector, NO_LABELS,
    util::{DeniedOnce, QueryFailure, classify_query_error, performance_schema_source_gate},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use tracing::{debug, info_span, instrument};
use tracing_futures::Instrument as _;

/// How many indexes each of the two lists holds: the most-read, and the largest unused.
pub const MAX_INDEXES: usize = 20;

const ROWS_READ: &str = "mariadb_index_usage_rows_read_total";
const UNUSED_INDEXES: &str = "mariadb_index_usage_unused_indexes";
const UNUSED_INDEX_SIZE: &str = "mariadb_index_usage_unused_index_size_bytes";
const SOURCE_INFO: &str = "mariadb_index_usage_source_info";

/// Where the reads per index come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `information_schema.INDEX_STATISTICS`, filled while `userstat` is on.
    Userstat,
    /// `performance_schema.table_io_waits_summary_by_index_usage`.
    PerformanceSchema,
}

impl Source {
    /// The value of the `source` label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Userstat => "userstat",
            Self::PerformanceSchema => "performance_schema",
        }
    }

    /// The reads the source has counted, as one branch of the collector's `UNION ALL`:
    /// schema, table and index name as bytes, four columns that only an index's own row
    /// fills, the rows read, no size and no mark of a partition.
    const fn reads(self) -> &'static str {
        match self {
            Self::Userstat => {
                "SELECT CAST(TABLE_SCHEMA AS BINARY), CAST(TABLE_NAME AS BINARY),
                        CAST(INDEX_NAME AS BINARY), NULL, NULL, NULL, NULL, ROWS_READ, NULL, NULL
                 FROM information_schema.INDEX_STATISTICS"
            }
            Self::PerformanceSchema => {
                "SELECT CAST(OBJECT_SCHEMA AS BINARY), CAST(OBJECT_NAME AS BINARY),
                        CAST(INDEX_NAME AS BINARY), NULL, NULL, NULL, NULL, COUNT_READ, NULL, NULL
                 FROM performance_schema.table_io_waits_summary_by_index_usage
                 WHERE OBJECT_TYPE = 'TABLE' AND INDEX_NAME IS NOT NULL"
            }
        }
    }
}

/// One index of the result: schema, table, index, rows read, whether it counts as unused,
/// its size in bytes if known, the number of unused indexes in all, and its rank among
/// the most-read and among the largest unused.
type IndexRow = (String, String, String, i64, i64, Option<i64>, i64, i64, i64);

/// Which indexes are read, and which are not (opt-in).
///
/// The reads come from `INDEX_STATISTICS` while `userstat` is on, else from the
/// Performance Schema while it collects table I/O for every table, else from nowhere:
/// the collector then publishes nothing.
///
/// "Unused" means no read since the source began to count: since the server started,
/// `userstat` was switched on, `FLUSH INDEX_STATISTICS`, or the summary table was
/// truncated. The server does not say when that was, so neither can this collector; an
/// index that looks unused an hour after a restart proves nothing.
///
/// Nor does either source say whether its counting was interrupted meanwhile. What is
/// checked is how the source is set up now. Reads made while `userstat` was off for a
/// time, while the Performance Schema was set to leave tables or accounts out, or by a
/// session that was taken out of its instrumentation and has since gone, were not
/// counted and have left no trace (measured on 11.8 for such a session). Before an
/// index is dropped for being unused, the history of the source has to be known.
///
/// Counted as unused are indexes that could be dropped for not being read:
///
/// - not `PRIMARY` and not unique: those enforce a constraint whether read or not;
/// - of type `BTREE` or `HASH`: a full-text search is not counted as a read of its index
///   by either source (measured on 11.4), and other index types were not measured.
///
/// An index that only backs a foreign key reads as unused, because the checks the
/// constraint makes are not counted either. The server refuses to drop such an index.
///
/// The size of an index comes from `InnoDB`'s persistent statistics
/// (`mysql.innodb_index_stats`), summed over the partitions of a table. It is as old as
/// those statistics, and other engines have none: their unused indexes are counted, not
/// listed.
///
/// Only the indexes of tables the exporter's account can see are counted and listed:
/// `information_schema.STATISTICS` shows nothing else. With the documented account that
/// is every table; with a narrower one the count is that of the schemas it may read.
#[derive(Clone)]
pub struct IndexUsageCollector {
    rows_read: IntGaugeVec,
    unused_indexes: IntGaugeVec,
    unused_index_size: IntGaugeVec,
    source_info: IntGaugeVec,
    denied: DeniedOnce,
}

impl IndexUsageCollector {
    /// Create a new `index_usage` collector.
    ///
    /// # Panics
    ///
    /// Panics if metric names are invalid (should not occur with static names).
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let rows_read = IntGaugeVec::new(
            Opts::new(
                ROWS_READ,
                "Rows read through an index since the source began to count, for the 20 \
                 most-read indexes",
            ),
            &["schema", "table", "index"],
        )
        .expect("valid mariadb_index_usage_rows_read_total metric");

        let unused_indexes = IntGaugeVec::new(
            Opts::new(
                UNUSED_INDEXES,
                "Non-unique BTREE and HASH indexes without a read since the source began to \
                 count (server start, userstat switched on, or a flush)",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_index_usage_unused_indexes metric");

        let unused_index_size = IntGaugeVec::new(
            Opts::new(
                UNUSED_INDEX_SIZE,
                "Size of the 20 largest unused indexes, from InnoDB's persistent statistics",
            ),
            &["schema", "table", "index"],
        )
        .expect("valid mariadb_index_usage_unused_index_size_bytes metric");

        let source_info = IntGaugeVec::new(
            Opts::new(
                SOURCE_INFO,
                "Where the reads per index come from: userstat or performance_schema",
            ),
            &["source"],
        )
        .expect("valid mariadb_index_usage_source_info metric");

        Self {
            rows_read,
            unused_indexes,
            unused_index_size,
            source_info,
            denied: DeniedOnce::default(),
        }
    }

    /// Rows read per index, for tests that seed or read series.
    #[must_use]
    pub const fn rows_read(&self) -> &IntGaugeVec {
        &self.rows_read
    }

    /// The number of unused indexes, for tests that seed or read series.
    #[must_use]
    pub const fn unused_indexes(&self) -> &IntGaugeVec {
        &self.unused_indexes
    }

    /// `Ok(None)` when the server cannot answer `result`'s question (the source is absent
    /// or the account may not read it); an error when the question itself failed.
    fn answered<T>(&self, source: &str, result: Result<T, sqlx::Error>) -> Result<Option<T>> {
        match result {
            Ok(answer) => Ok(Some(answer)),
            Err(e) => match classify_query_error(&e) {
                QueryFailure::Absent => {
                    debug!(error = %e, source, "not available; skipping");
                    Ok(None)
                }
                QueryFailure::Denied => {
                    self.denied.report(source, &e);
                    Ok(None)
                }
                QueryFailure::Fault => Err(e.into()),
            },
        }
    }

    /// The source that counts reads for every table right now, if one does.
    async fn source(&self, pool: &MySqlPool) -> Result<Option<Source>> {
        // The statistics tables exist whether or not `userstat` is on; while it is off
        // they hold what was counted before, or nothing.
        let userstat = sqlx::query_scalar::<_, i64>("SELECT @@global.userstat")
            .fetch_one(pool)
            .await;
        if self
            .answered("@@global.userstat", userstat)?
            .is_some_and(|on| on != 0)
        {
            return Ok(Some(Source::Userstat));
        }

        if performance_schema_source_gate(
            pool,
            &self.denied,
            &["global_instrumentation"],
            &["wait/io/table/sql/handler"],
        )
        .await?
        .is_some()
        {
            return Ok(None);
        }
        // The Performance Schema counts what it has room for and what it is set up to
        // watch. A table it lost, or was told to leave out, has no reads on record, and
        // every index of it would be reported as unused.
        let lost = sqlx::query_scalar::<_, i64>(
            "SELECT CAST(COALESCE(SUM(VARIABLE_VALUE), 0) AS SIGNED)
             FROM information_schema.GLOBAL_STATUS
             WHERE VARIABLE_NAME IN ('PERFORMANCE_SCHEMA_INDEX_STAT_LOST',
                                     'PERFORMANCE_SCHEMA_TABLE_INSTANCES_LOST',
                                     'PERFORMANCE_SCHEMA_TABLE_HANDLES_LOST',
                                     'PERFORMANCE_SCHEMA_THREAD_INSTANCES_LOST')",
        )
        .fetch_one(pool)
        .await;
        match self.answered("performance_schema lost counters", lost)? {
            Some(0) => {}
            lost => {
                debug!(?lost, "performance_schema did not record every table; skipping");
                return Ok(None);
            }
        }
        let watched = sqlx::query_as::<_, (i64, i64)>(
            "SELECT CAST(COALESCE(SUM(OBJECT_SCHEMA = '%' AND OBJECT_NAME = '%'
                                      AND ENABLED = 'YES'), 0) AS SIGNED),
                    CAST(COALESCE(SUM(ENABLED <> 'YES' AND OBJECT_SCHEMA NOT IN
                                      ('mysql', 'information_schema', 'performance_schema')),
                                  0) AS SIGNED)
             FROM performance_schema.setup_objects
             WHERE OBJECT_TYPE = 'TABLE'",
        )
        .fetch_one(pool)
        .await;
        match self.answered("performance_schema.setup_objects", watched)? {
            Some((1.., 0)) => {}
            watched => {
                debug!(?watched, "performance_schema does not watch every table; skipping");
                return Ok(None);
            }
        }
        // While the `thread_instrumentation` consumer is on, a read counts only if the
        // thread that makes it is instrumented (measured on 11.4: after `UPDATE
        // performance_schema.threads SET INSTRUMENTED = 'NO'` for a session, or with the
        // row of `setup_actors` disabled for a new one, its reads left `COUNT_READ` as it
        // was; with the consumer off they were counted). So every account has to be
        // instrumented, and every thread there is. A thread that was not and is gone has
        // left no trace: like the moment the counting began, that cannot be known.
        let threads = sqlx::query_as::<_, (i64, i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM performance_schema.setup_consumers
                     WHERE NAME = 'thread_instrumentation' AND ENABLED = 'YES'),
                    (SELECT COUNT(*) FROM performance_schema.setup_actors
                     WHERE HOST = '%' AND USER = '%' AND ENABLED = 'YES'),
                    (SELECT COUNT(*) FROM performance_schema.setup_actors
                     WHERE ENABLED <> 'YES'),
                    (SELECT COUNT(*) FROM performance_schema.threads
                     WHERE INSTRUMENTED <> 'YES')",
        )
        .fetch_one(pool)
        .await;
        match self.answered("performance_schema thread instrumentation", threads)? {
            Some((0, ..) | (_, 1.., 0, 0)) => Ok(Some(Source::PerformanceSchema)),
            threads => {
                debug!(
                    ?threads,
                    "performance_schema does not count the reads of every thread; skipping"
                );
                Ok(None)
            }
        }
    }

    #[instrument(skip(self, pool), level = "debug")]
    async fn collect_inner(&self, pool: &MySqlPool) -> Result<Collected> {
        let Some(source) = self.source(pool).await? else {
            return Ok(Collected::Skipped);
        };

        let system_schemas = crate::collectors::util::SYSTEM_SCHEMAS
            .iter()
            .map(|schema| format!("'{schema}'"))
            .collect::<Vec<_>>()
            .join(",");
        // `--exclude-databases` names are user input: bound, and compared as bytes.
        let placeholders = crate::collectors::util::excluded_databases_placeholders();
        let user_excluded = if placeholders.is_empty() {
            String::new()
        } else {
            format!(" AND CAST(s.TABLE_SCHEMA AS BINARY) NOT IN ({placeholders})")
        };
        let reads = source.reads();

        // Three lists are brought together by the name of the index: the indexes that
        // exist (`STATISTICS`, one row per column: the first column stands for the index),
        // the reads the source counted, and the sizes `InnoDB` has on record.
        //
        // `InnoDB` records the size of a partition under `table#P#partition`, or
        // `table#P#partition#SP#subpartition`. A table, and a partition, may have `#P#`
        // in its own name, so the name does not tell which table a row belongs to:
        // `information_schema.PARTITIONS` does. Its partitions are looked up in the
        // statistics by their exact names (a lookup by primary key for each), and every
        // other row counts for the table it names.
        //
        // A table may even be called what a partition of another table is recorded as,
        // and the statistics then have one row for the two. Each row of a partition is
        // therefore brought in twice: with its size for the partitioned table, and as a
        // mark under its own name, where it makes the size of an index of such a table
        // unknown instead of another table's.
        //
        // They are stacked and grouped, not joined. Joined, the server compared every
        // index with every row of the reads: 8.5 s for 8000 indexes with `userstat`, 4.9 s
        // with the Performance Schema, against 0.24 s this way, for the same rows
        // (measured on 11.4). A group without a row from `STATISTICS` is an index the
        // account cannot see, of a schema that is left out, or one that is gone.
        //
        // The names are grouped as bytes: under the collation of these columns `Orders`
        // and `orders` are one name, and the reads of one table's index would hide that
        // the other's has none.
        //
        // Both lists are ranked here, in one pass over `STATISTICS`, which opens every
        // table. The row ranked first by reads is always returned, so that the number of
        // unused indexes arrives even when neither list has an entry.
        let query = format!(
            "SELECT table_schema, table_name, index_name,
                    CAST(rows_read AS SIGNED), CAST(unused AS SIGNED),
                    CAST(size_bytes AS SIGNED), CAST(unused_total AS SIGNED),
                    CAST(read_rank AS SIGNED), CAST(size_rank AS SIGNED)
             FROM (
               SELECT x.*,
                      ROW_NUMBER() OVER (ORDER BY x.rows_read DESC, x.s, x.t, x.i) AS read_rank,
                      ROW_NUMBER() OVER (
                        PARTITION BY x.unused
                        ORDER BY x.size_bytes IS NULL, x.size_bytes DESC, x.s, x.t, x.i
                      ) AS size_rank,
                      SUM(x.unused) OVER () AS unused_total
               FROM (
                 SELECT u.s, u.t, u.i,
                        MAX(u.table_schema) AS table_schema, MAX(u.table_name) AS table_name,
                        MAX(u.index_name) AS index_name,
                        COALESCE(SUM(u.rows_read), 0) AS rows_read,
                        (MAX(u.droppable) = 1 AND COALESCE(SUM(u.rows_read), 0) = 0) AS unused,
                        IF(MAX(u.of_partition) IS NULL, SUM(u.size_bytes), NULL) AS size_bytes
                 FROM (
                   SELECT CAST(s.TABLE_SCHEMA AS BINARY) AS s, CAST(s.TABLE_NAME AS BINARY) AS t,
                          CAST(s.INDEX_NAME AS BINARY) AS i,
                          s.TABLE_SCHEMA AS table_schema, s.TABLE_NAME AS table_name,
                          s.INDEX_NAME AS index_name,
                          (s.NON_UNIQUE = 1 AND s.INDEX_TYPE IN ('BTREE', 'HASH')) AS droppable,
                          NULL AS rows_read, NULL AS size_bytes, NULL AS of_partition
                   FROM information_schema.STATISTICS s
                   WHERE s.SEQ_IN_INDEX = 1
                     AND s.TABLE_SCHEMA NOT IN ({system_schemas}){user_excluded}
                   UNION ALL
                   {reads}
                   UNION ALL
                   SELECT CAST(database_name AS BINARY), CAST(table_name AS BINARY),
                          CAST(index_name AS BINARY), NULL, NULL, NULL, NULL, NULL,
                          stat_value * @@innodb_page_size, NULL
                   FROM mysql.innodb_index_stats
                   WHERE stat_name = 'size'
                   UNION ALL
                   SELECT CAST(p.TABLE_SCHEMA AS BINARY),
                          CAST(IF(w.as_mark, st.table_name, p.TABLE_NAME) AS BINARY),
                          CAST(st.index_name AS BINARY), NULL, NULL, NULL, NULL, NULL,
                          IF(w.as_mark, NULL, st.stat_value * @@innodb_page_size),
                          IF(w.as_mark, 1, NULL)
                   FROM information_schema.PARTITIONS p
                   JOIN mysql.innodb_index_stats st
                     ON st.database_name = p.TABLE_SCHEMA
                    AND st.table_name = CONCAT(p.TABLE_NAME, '#P#', p.PARTITION_NAME,
                          COALESCE(CONCAT('#SP#', p.SUBPARTITION_NAME), ''))
                    AND st.stat_name = 'size'
                   JOIN (SELECT 0 AS as_mark UNION ALL SELECT 1) w
                   WHERE p.PARTITION_NAME IS NOT NULL
                 ) u
                 GROUP BY u.s, u.t, u.i
                 HAVING MAX(u.droppable) IS NOT NULL
               ) x
             ) ranked
             WHERE read_rank = 1
                OR (rows_read > 0 AND read_rank <= {MAX_INDEXES})
                OR (unused = 1 AND size_bytes IS NOT NULL AND size_rank <= {MAX_INDEXES})"
        );

        let mut statement = sqlx::query_as::<_, IndexRow>(sqlx::AssertSqlSafe(query));
        for schema in crate::collectors::util::get_excluded_databases() {
            statement = statement.bind(schema.as_str());
        }
        let span = info_span!(
            "db.query",
            db.system = "mysql",
            db.operation = "SELECT",
            db.statement = "SELECT the most-read and the largest unused indexes",
            otel.kind = "client"
        );
        let rows = statement.fetch_all(pool).instrument(span).await;
        let Some(rows) = self.answered("index usage", rows)? else {
            return Ok(Collected::Skipped);
        };

        debug!(source = source.label(), rows = rows.len(), "index usage read");
        self.publish(source, &rows);
        Ok(Collected::Fresh)
    }

    /// Replace the published snapshot with `rows`.
    ///
    /// Called only after the statement succeeded: an error must not destroy the last good
    /// snapshot, while a result, an empty one included, is the new truth.
    fn publish(&self, source: Source, rows: &[IndexRow]) {
        self.reset();
        self.source_info
            .with_label_values(&[source.label()])
            .set(1);

        let limit = i64::try_from(MAX_INDEXES).unwrap_or(i64::MAX);
        // The same on every row; without a row there is no index at all, and none unused.
        let mut unused_total = 0;
        for (schema, table, index, rows_read, unused, size, total, read_rank, size_rank) in rows {
            unused_total = *total;
            let labels = [schema.as_str(), table.as_str(), index.as_str()];
            if *rows_read > 0 && *read_rank <= limit {
                self.rows_read.with_label_values(&labels).set(*rows_read);
            }
            if let Some(size) = size
                && *unused != 0
                && *size_rank <= limit
            {
                self.unused_index_size.with_label_values(&labels).set(*size);
            }
        }
        self.unused_indexes
            .with_label_values(&NO_LABELS)
            .set(unused_total);
    }

    fn reset(&self) {
        self.rows_read.reset();
        self.unused_indexes.reset();
        self.unused_index_size.reset();
        self.source_info.reset();
    }
}

impl Default for IndexUsageCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for IndexUsageCollector {
    fn name(&self) -> &'static str {
        "index_usage"
    }

    #[instrument(
        skip(self, registry),
        level = "info",
        err,
        fields(collector = "index_usage")
    )]
    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.rows_read.clone()))?;
        registry.register(Box::new(self.unused_indexes.clone()))?;
        registry.register(Box::new(self.unused_index_size.clone()))?;
        registry.register(Box::new(self.source_info.clone()))?;
        Ok(())
    }

    #[instrument(skip(self, pool), level = "info", err, fields(collector = "index_usage", otel.kind = "internal"))]
    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move { self.collect_inner(pool).await })
    }

    fn reset_metrics(&self) {
        self.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::published_samples;

    #[allow(clippy::too_many_arguments)]
    fn row(
        table: &str,
        index: &str,
        rows_read: i64,
        unused: bool,
        size: Option<i64>,
        unused_total: i64,
        read_rank: i64,
        size_rank: i64,
    ) -> IndexRow {
        (
            "app".to_string(),
            table.to_string(),
            index.to_string(),
            rows_read,
            i64::from(unused),
            size,
            unused_total,
            read_rank,
            size_rank,
        )
    }

    #[test]
    fn collector_is_named_and_opt_in() {
        let collector = IndexUsageCollector::new();
        assert_eq!(collector.name(), "index_usage");
        assert!(!collector.enabled_by_default());
    }

    #[test]
    fn each_index_lands_in_the_list_it_belongs_to() {
        let collector = IndexUsageCollector::new();
        collector.publish(
            Source::Userstat,
            &[
                row("orders", "by_customer", 100, false, Some(147_456), 3, 1, 4),
                row("orders", "never_read", 0, true, Some(1_589_248), 3, 9, 1),
                row("parted", "by_v", 0, true, Some(49_152), 3, 10, 2),
            ],
        );

        assert_eq!(published_samples(&collector.rows_read), 1);
        assert_eq!(
            collector
                .rows_read
                .with_label_values(&["app", "orders", "by_customer"])
                .get(),
            100
        );
        // A read index has a size too; it is not an unused index's size.
        assert_eq!(published_samples(&collector.unused_index_size), 2);
        assert_eq!(
            collector
                .unused_index_size
                .with_label_values(&["app", "orders", "never_read"])
                .get(),
            1_589_248
        );
        assert_eq!(collector.unused_indexes.with_label_values(&NO_LABELS).get(), 3);
        assert_eq!(
            collector.source_info.with_label_values(&["userstat"]).get(),
            1
        );
        assert_eq!(published_samples(&collector.source_info), 1);
    }

    /// The statement always returns the index ranked first by reads, read or not, to
    /// carry the number of unused indexes. That row alone must not start a list.
    #[test]
    fn the_row_that_carries_the_count_publishes_no_series_of_its_own() {
        let collector = IndexUsageCollector::new();
        // Nothing read, and the only unused index has no known size (not InnoDB).
        collector.publish(
            Source::PerformanceSchema,
            &[row("my", "by_j", 0, true, None, 1, 1, 1)],
        );

        assert_eq!(published_samples(&collector.rows_read), 0);
        assert_eq!(published_samples(&collector.unused_index_size), 0);
        assert_eq!(collector.unused_indexes.with_label_values(&NO_LABELS).get(), 1);
        assert_eq!(
            collector
                .source_info
                .with_label_values(&["performance_schema"])
                .get(),
            1
        );
    }

    #[test]
    fn a_server_without_indexes_has_none_unused() {
        let collector = IndexUsageCollector::new();
        collector.publish(Source::Userstat, &[]);
        assert_eq!(published_samples(&collector.unused_indexes), 1);
        assert_eq!(collector.unused_indexes.with_label_values(&NO_LABELS).get(), 0);
        assert_eq!(published_samples(&collector.rows_read), 0);
    }

    #[test]
    fn ranks_beyond_the_limit_are_not_published() {
        let collector = IndexUsageCollector::new();
        collector.publish(
            Source::Userstat,
            &[
                row("a", "read_late", 5, false, None, 2, 21, 1),
                row("b", "unused_late", 0, true, Some(4096), 2, 30, 21),
            ],
        );
        assert_eq!(published_samples(&collector.rows_read), 0);
        assert_eq!(published_samples(&collector.unused_index_size), 0);
    }

    #[test]
    fn a_new_snapshot_and_a_reset_drop_old_series() {
        let collector = IndexUsageCollector::new();
        collector.publish(
            Source::Userstat,
            &[row("orders", "by_customer", 100, false, None, 0, 1, 1)],
        );
        collector.publish(
            Source::PerformanceSchema,
            &[row("orders", "by_status", 7, false, None, 0, 1, 1)],
        );
        assert_eq!(published_samples(&collector.rows_read), 1);
        // One source at a time.
        assert_eq!(published_samples(&collector.source_info), 1);

        Collector::reset_metrics(&collector);
        for samples in [
            published_samples(&collector.rows_read),
            published_samples(&collector.unused_indexes),
            published_samples(&collector.unused_index_size),
            published_samples(&collector.source_info),
        ] {
            assert_eq!(samples, 0);
        }
    }
}
