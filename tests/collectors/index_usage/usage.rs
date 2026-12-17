//! Integration tests for the `index_usage` collector on the test server as it is.
//!
//! Which indexes it reports as read and as unused, from each of its two sources and from
//! neither, is checked in `tests/index_usage_sources.rs`: the sources are global server
//! settings, so each of those tests has a server of its own.

use super::super::common;
use anyhow::Result;
use mariadb_exporter::collectors::index_usage::{IndexUsageCollector, MAX_INDEXES};
use mariadb_exporter::collectors::{Collector, all_factories};
use prometheus::Registry;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::str::FromStr as _;

const ROWS_READ: &str = "mariadb_index_usage_rows_read_total";
const UNUSED_INDEXES: &str = "mariadb_index_usage_unused_indexes";
const UNUSED_INDEX_SIZE: &str = "mariadb_index_usage_unused_index_size_bytes";
const SOURCE_INFO: &str = "mariadb_index_usage_source_info";

const FAMILIES: [&str; 4] = [ROWS_READ, UNUSED_INDEXES, UNUSED_INDEX_SIZE, SOURCE_INFO];

/// Every sample of one family: its labels and its value.
fn samples(registry: &Registry, family: &str) -> Vec<(Vec<(String, String)>, f64)> {
    registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .flat_map(|f| f.get_metric().iter())
        .map(|metric| {
            let labels = metric
                .get_label()
                .iter()
                .map(|label| (label.name().to_string(), label.value().to_string()))
                .collect();
            (labels, metric.get_gauge().value())
        })
        .collect()
}

#[tokio::test]
async fn test_index_usage_collector_is_registered_in_the_factory() {
    let factories = all_factories();
    assert!(
        factories.iter().any(|(name, _)| *name == "index_usage"),
        "--collector.index_usage must resolve through all_factories()"
    );
    let collector = IndexUsageCollector::new();
    assert_eq!(collector.name(), "index_usage");
    assert!(
        !collector.enabled_by_default(),
        "the collector opens every table and publishes their names: it must be opt-in"
    );
}

#[tokio::test]
async fn test_index_usage_collector_registers_without_error() -> Result<()> {
    let collector = IndexUsageCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    assert!(
        collector.register_metrics(&registry).is_err(),
        "registering twice must be refused, not silently doubled"
    );
    Ok(())
}

/// Against the test server as it is, whatever it holds: no error, one source, one count,
/// and no more than the bounded lists.
#[tokio::test]
async fn test_index_usage_collector_collects_from_the_test_server() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let userstat: i64 = sqlx::query_scalar("SELECT @@global.userstat")
        .fetch_one(&pool)
        .await?;
    let collector = IndexUsageCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    collector.collect(&pool).await?;
    pool.close().await;

    let source = samples(&registry, SOURCE_INFO);
    if userstat == 0 && source.is_empty() {
        // Neither source counts on this server; that case has its own test.
        for family in FAMILIES {
            assert!(samples(&registry, family).is_empty(), "{family}");
        }
        return Ok(());
    }
    let expected = if userstat == 0 {
        "performance_schema"
    } else {
        "userstat"
    };
    assert_eq!(
        source,
        [(vec![("source".to_string(), expected.to_string())], 1.0)]
    );

    let unused = samples(&registry, UNUSED_INDEXES);
    assert_eq!(unused.len(), 1, "{unused:?}");
    let read = samples(&registry, ROWS_READ);
    assert!(read.len() <= MAX_INDEXES, "{} series", read.len());
    assert!(
        read.iter().all(|(_, rows)| *rows > 0.0),
        "an index without a read is not among the most-read: {read:?}"
    );
    let sizes = samples(&registry, UNUSED_INDEX_SIZE);
    assert!(sizes.len() <= MAX_INDEXES, "{} series", sizes.len());
    assert!(unused.iter().all(|(_, count)| *count >= 0.0), "{unused:?}");
    // Every listed index is one of those counted.
    let counted = unused.first().map_or(0.0, |(_, count)| *count);
    assert!(
        f64::from(u32::try_from(sizes.len())?) <= counted,
        "{} unused indexes listed, {counted} counted",
        sizes.len()
    );
    Ok(())
}

/// The sizes come from `mysql.innodb_index_stats`. An account that may not read it gets
/// an error from the one statement, and the collector then publishes nothing: half an
/// answer (the count without the list) would look like a server without large unused
/// indexes.
#[tokio::test]
async fn test_index_usage_collector_publishes_nothing_without_access_to_its_tables() -> Result<()> {
    const USER: &str = "mdbexp_index_noread";

    let admin = common::create_test_pool().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP USER IF EXISTS '{USER}'@'%'; CREATE USER '{USER}'@'%' IDENTIFIED BY 'noread';"
    )))
    .execute(&admin)
    .await?;

    let checked = async {
        let options = MySqlConnectOptions::from_str(&common::get_test_dsn())?
            .username(USER)
            .password("noread")
            .database("information_schema");
        let pool = MySqlPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(options)
            .await?;

        let collector = IndexUsageCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry)?;
        // What an earlier scrape, with the privilege, would have left.
        collector
            .rows_read()
            .with_label_values(&["app", "orders", "by_customer"])
            .set(100);
        collector
            .unused_indexes()
            .with_label_values::<&str>(&[])
            .set(3);

        let collected = collector.collect(&pool).await;
        pool.close().await;
        collected?;
        for family in FAMILIES {
            let left = samples(&registry, family);
            anyhow::ensure!(left.is_empty(), "{family} still publishes {left:?}");
        }
        Ok(())
    }
    .await;

    let dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP USER IF EXISTS '{USER}'@'%'"
    )))
    .execute(&admin)
    .await;
    admin.close().await;
    dropped?;
    checked
}

/// A query error is a fault: it is reported, and the last snapshot stays.
#[tokio::test]
async fn test_index_usage_collector_keeps_its_snapshot_on_a_query_error() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let collector = IndexUsageCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector
        .rows_read()
        .with_label_values(&["app", "orders", "by_customer"])
        .set(100);

    pool.close().await;
    assert!(
        collector.collect(&pool).await.is_err(),
        "a closed pool must be reported as an error"
    );
    let kept = samples(&registry, ROWS_READ);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(
        kept.iter()
            .all(|(_, value)| (value - 100.0).abs() < f64::EPSILON)
    );
    Ok(())
}
