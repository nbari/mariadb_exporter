//! Feature-transition tests: a source that goes away must take its series with it.
//!
//! These tests mutate global server state (plugins, `@@userstat`), so each one runs against
//! its **own** isolated container and seeds everything it needs. They never touch a
//! lived-in database and never share a server with the rest of the suite.
//!
//! When no container runtime is reachable the tests skip with an explicit message, unless
//! `CI=true` or `MARIADB_EXPORTER_REQUIRE_TESTCONTAINERS=1` forces them to be required.

#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]

use mariadb_exporter::collectors::{
    Collector, locks::LocksCollector, query_response_time::QueryResponseTimeCollector,
    statements::StatementsCollector, userstat::UserStatCollector,
};
use prometheus::Registry;

#[path = "common/containers.rs"]
mod containers;

fn published(registry: &Registry, metric: &str) -> usize {
    registry
        .gather()
        .iter()
        .filter(|mf| mf.name() == metric)
        .map(|mf| mf.get_metric().len())
        .sum()
}

/// Plugin installed -> removed.
///
/// While `query_response_time` is installed the histogram is real data. Once the plugin is
/// uninstalled the source is gone, so the bucket, the count *and* the sum must all
/// disappear together — a histogram that keeps its `_count` after losing its buckets is
/// worse than no histogram at all.
#[tokio::test]
async fn plugin_installed_to_removed_clears_the_whole_histogram() -> anyhow::Result<()> {
    let Some((_container, pool)) = containers::isolated_mariadb(
        "plugin_installed_to_removed_clears_the_whole_histogram",
        &[],
    )
    .await?
    else {
        return Ok(());
    };

    if sqlx::query("INSTALL SONAME 'query_response_time'")
        .execute(&pool)
        .await
        .is_err()
    {
        eprintln!("query_response_time plugin not available in this image; skipping");
        return Ok(());
    }
    sqlx::query("SET GLOBAL query_response_time_stats = ON")
        .execute(&pool)
        .await?;
    sqlx::query("SELECT SLEEP(0.01)").execute(&pool).await?;

    let collector = QueryResponseTimeCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    collector.collect(&pool).await?;
    assert!(
        published(
            &registry,
            "mariadb_info_schema_query_response_time_seconds_bucket"
        ) > 0,
        "the installed plugin should publish buckets"
    );
    assert_eq!(
        published(
            &registry,
            "mariadb_info_schema_query_response_time_seconds_count"
        ),
        1,
        "the installed plugin should publish a count"
    );

    sqlx::query("UNINSTALL SONAME 'query_response_time'")
        .execute(&pool)
        .await?;

    collector.collect(&pool).await?;

    assert_eq!(
        published(
            &registry,
            "mariadb_info_schema_query_response_time_seconds_bucket"
        ),
        0,
        "an uninstalled plugin must remove its buckets"
    );
    assert_eq!(
        published(
            &registry,
            "mariadb_info_schema_query_response_time_seconds_count"
        ),
        0,
        "an uninstalled plugin must remove its count, not freeze the last one"
    );
    assert_eq!(
        published(
            &registry,
            "mariadb_info_schema_query_response_time_seconds_sum"
        ),
        0,
        "an uninstalled plugin must remove its sum, not freeze the last one"
    );

    pool.close().await;
    Ok(())
}

/// `userstat` enabled -> disabled.
///
/// With `@@userstat = 0` the server stops maintaining `information_schema.USER_STATISTICS`
/// entirely. Keeping the last per-user counters would misreport a server that is no longer
/// measuring anything, so the whole surface has to go.
#[tokio::test]
async fn userstat_enabled_to_disabled_clears_per_user_series() -> anyhow::Result<()> {
    let Some((_container, pool)) =
        containers::isolated_mariadb("userstat_enabled_to_disabled_clears_per_user_series", &[])
            .await?
    else {
        return Ok(());
    };

    sqlx::query("SET GLOBAL userstat = 1")
        .execute(&pool)
        .await?;
    sqlx::query("SELECT 1").execute(&pool).await?;

    let collector = UserStatCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    collector.collect(&pool).await?;
    let before = published(&registry, "mariadb_info_schema_userstats_connections_total");
    assert!(
        before > 0,
        "enabled userstat should publish per-user counters"
    );

    sqlx::query("SET GLOBAL userstat = 0")
        .execute(&pool)
        .await?;

    collector.collect(&pool).await?;

    assert_eq!(
        published(&registry, "mariadb_info_schema_userstats_connections_total"),
        0,
        "disabled userstat must remove the per-user counters it owned"
    );
    assert_eq!(
        published(&registry, "mariadb_info_schema_userstats_rows_read_total"),
        0,
        "disabled userstat must remove every series it owned"
    );

    pool.close().await;
    Ok(())
}

/// `performance_schema` off — `MariaDB`'s default, and the stock image's — leaves its
/// tables in place but empty. The statements and locks collectors once summed those empty
/// tables and published zeros as if they were measurements; they must skip instead, so
/// none of their series exist.
#[tokio::test]
async fn performance_schema_off_publishes_no_statement_or_lock_series() -> anyhow::Result<()> {
    let Some((_container, pool)) = containers::isolated_mariadb(
        "performance_schema_off_publishes_no_statement_or_lock_series",
        &[],
    )
    .await?
    else {
        return Ok(());
    };

    let enabled: i64 = sqlx::query_scalar("SELECT @@performance_schema")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        enabled, 0,
        "the stock image runs with performance_schema off"
    );

    let statements = StatementsCollector::new();
    let locks = LocksCollector::new();
    let registry = Registry::new();
    statements.register_metrics(&registry)?;
    locks.register_metrics(&registry)?;
    statements.collect(&pool).await?;
    locks.collect(&pool).await?;

    for metric in [
        "mariadb_perf_schema_digest_total",
        "mariadb_perf_schema_digest_latency_seconds_total",
        "mariadb_perf_schema_metadata_lock_count",
        "mariadb_perf_schema_table_lock_waits",
    ] {
        assert_eq!(published(&registry, metric), 0, "{metric} was published");
    }

    pool.close().await;
    Ok(())
}

/// Collection switched off: with `query_response_time_stats = OFF` the plugin table keeps
/// its last counts but stops growing, so the histogram must disappear rather than be served
/// frozen as if no query had run since.
#[tokio::test]
async fn query_response_time_stats_off_clears_the_histogram() -> anyhow::Result<()> {
    let Some((_container, pool)) =
        containers::isolated_mariadb("query_response_time_stats_off_clears_the_histogram", &[])
            .await?
    else {
        return Ok(());
    };

    if sqlx::query("INSTALL SONAME 'query_response_time'")
        .execute(&pool)
        .await
        .is_err()
    {
        eprintln!("query_response_time plugin not available in this image; skipping");
        return Ok(());
    }
    sqlx::query("SET GLOBAL query_response_time_stats = ON")
        .execute(&pool)
        .await?;
    sqlx::query("SELECT SLEEP(0.01)").execute(&pool).await?;

    let collector = QueryResponseTimeCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector.collect(&pool).await?;
    assert_eq!(
        published(
            &registry,
            "mariadb_info_schema_query_response_time_seconds_count"
        ),
        1,
        "collecting: the count is published"
    );

    sqlx::query("SET GLOBAL query_response_time_stats = OFF")
        .execute(&pool)
        .await?;
    collector.collect(&pool).await?;
    for metric in [
        "mariadb_info_schema_query_response_time_seconds_bucket",
        "mariadb_info_schema_query_response_time_seconds_count",
        "mariadb_info_schema_query_response_time_seconds_sum",
    ] {
        assert_eq!(published(&registry, metric), 0, "{metric} served frozen");
    }

    pool.close().await;
    Ok(())
}
