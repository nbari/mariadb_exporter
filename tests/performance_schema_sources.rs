//! A `performance_schema` source that is on but cannot record publishes nothing.
//!
//! Each test starts a disposable server with the settings it needs.

mod common;

use anyhow::Result;
use mariadb_exporter::collectors::{Collector, statements::StatementsCollector};
use prometheus::Registry;

/// With `performance_schema_digests_size = 0` both digest consumers stay on but the digest
/// table never holds a row, so its sums read 0. The collector once published
/// `mariadb_perf_schema_digest_total 0` there as if no statement had run.
#[tokio::test]
async fn a_digest_table_without_room_publishes_no_statement_series() -> Result<()> {
    let Some((_container, pool)) = common::containers::isolated_mariadb(
        "a_digest_table_without_room_publishes_no_statement_series",
        &[
            "--performance-schema=ON",
            "--performance-schema-digests-size=0",
        ],
    )
    .await?
    else {
        return Ok(());
    };
    sqlx::raw_sql("SELECT 1; SELECT 2").execute(&pool).await?;

    let collector = StatementsCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;
    pool.close().await;
    collected?;

    let published: Vec<String> = registry
        .gather()
        .iter()
        .map(|family| family.name().to_string())
        .filter(|name| name.starts_with("mariadb_perf_schema_digest"))
        .collect();
    assert!(published.is_empty(), "published {published:?}");
    Ok(())
}
