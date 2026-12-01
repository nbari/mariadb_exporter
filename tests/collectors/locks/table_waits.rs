use super::super::common;
use anyhow::Result;
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::locks::LocksCollector;
use prometheus::Registry;

/// With `performance_schema` on, the table lock wait total is read and published. The
/// collector once queried `table_lock_waits_summary_global`, which MariaDB does not have,
/// so it skipped on every scrape and the gauge never appeared.
#[tokio::test]
async fn test_table_lock_waits_are_published_with_performance_schema() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let enabled: i64 = sqlx::query_scalar("SELECT @@performance_schema")
        .fetch_one(&pool)
        .await?;
    if enabled == 0 {
        println!("performance_schema is off on this server, skipping");
        pool.close().await;
        return Ok(());
    }

    let collector = LocksCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector.collect(&pool).await?;

    let published = registry
        .gather()
        .iter()
        .any(|family| family.name() == "mariadb_perf_schema_table_lock_waits");
    assert!(
        published,
        "mariadb_perf_schema_table_lock_waits must be published when performance_schema is on"
    );

    pool.close().await;
    Ok(())
}
