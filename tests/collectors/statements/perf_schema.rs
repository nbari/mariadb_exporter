use super::super::common;
use anyhow::Result;
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::statements::StatementsCollector;
use prometheus::Registry;

#[tokio::test]
async fn test_statements_collector_registers_without_error() -> Result<()> {
    let collector = StatementsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    Ok(())
}

#[tokio::test]
async fn test_statements_collector_has_all_metrics() -> Result<()> {
    let pool = common::create_test_pool().await?;

    // Check if performance_schema is available
    let perf_schema_check = common::table_exists(
        &pool,
        "performance_schema",
        "events_statements_summary_by_digest",
    )
    .await?;

    if !perf_schema_check {
        println!(
            "performance_schema.events_statements_summary_by_digest not available, skipping test"
        );
        pool.close().await;
        return Ok(());
    }

    let collector = StatementsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;
    collector.collect(&pool).await?;

    let metric_families = registry.gather();

    let expected_metrics = vec![
        "mariadb_perf_schema_digest_total",
        "mariadb_perf_schema_digest_errors_total",
        "mariadb_perf_schema_digest_warnings_total",
        "mariadb_perf_schema_digest_rows_examined_total",
        "mariadb_perf_schema_digest_rows_sent_total",
        "mariadb_perf_schema_digest_latency_seconds_total",
    ];

    for metric_name in expected_metrics {
        let found = metric_families.iter().any(|m| m.name() == metric_name);
        assert!(
            found,
            "Metric {} should exist. Found: {:?}",
            metric_name,
            metric_families
                .iter()
                .map(prometheus::proto::MetricFamily::name)
                .collect::<Vec<_>>()
        );
    }

    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn test_statements_collector_gracefully_handles_missing_performance_schema() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let collector = StatementsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    // Should not panic even if performance_schema is missing or disabled
    let result = collector.collect(&pool).await;
    assert!(
        result.is_ok(),
        "Collector should handle missing performance_schema gracefully"
    );

    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn test_statements_collector_with_realistic_workload() -> Result<()> {
    let pool = common::create_test_pool().await?;

    // Check if performance_schema is available
    let perf_schema_check = common::table_exists(
        &pool,
        "performance_schema",
        "events_statements_summary_by_digest",
    )
    .await?;

    if !perf_schema_check {
        println!("performance_schema not available, skipping test");
        pool.close().await;
        return Ok(());
    }

    // Generate some queries to populate performance_schema
    let _ = sqlx::query("SELECT 1").fetch_one(&pool).await;
    let _ = sqlx::query("SELECT 2").fetch_one(&pool).await;
    let _ = sqlx::query("SELECT VERSION()").fetch_one(&pool).await;

    let collector = StatementsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;
    collector.collect(&pool).await?;

    let metric_families = registry.gather();

    // Should have collected digest data
    let digest_total = metric_families
        .iter()
        .find(|m| m.name() == "mariadb_perf_schema_digest_total");

    assert!(digest_total.is_some(), "Digest total metric should exist");
    if let Some(metric) = digest_total {
        let metrics = metric.get_metric();
        assert!(
            !metrics.is_empty(),
            "Digest total should have at least one sample"
        );
    }

    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn test_statements_collector_handles_null_values() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let perf_schema_check = common::table_exists(
        &pool,
        "performance_schema",
        "events_statements_summary_by_digest",
    )
    .await?;

    if !perf_schema_check {
        println!("performance_schema not available, skipping test");
        pool.close().await;
        return Ok(());
    }

    let collector = StatementsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    // Should handle NULL digest or schema names gracefully
    let result = collector.collect(&pool).await;
    assert!(
        result.is_ok(),
        "Should handle NULL values in performance_schema"
    );

    pool.close().await;
    Ok(())
}

/// Top digests are labelled by the digest hash, and the statement text, truncated, sits on
/// a separate info metric with the same `digest` and `schema`. The text used to be the
/// label itself: up to a kilobyte, and a new series for every statement entering the top 5.
#[tokio::test]
async fn test_top_digests_are_labelled_by_hash_with_text_on_an_info_metric() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let enabled: i64 = sqlx::query_scalar("SELECT @@performance_schema")
        .fetch_one(&pool)
        .await?;
    if enabled == 0 {
        println!("performance_schema is off on this server, skipping");
        pool.close().await;
        return Ok(());
    }
    // Make sure there is at least one digest to report.
    sqlx::query("SELECT 1").execute(&pool).await?;

    let collector = StatementsCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;
    pool.close().await;
    collected?;

    let families = registry.gather();
    let labels = |name: &str, label: &str| -> Vec<String> {
        families
            .iter()
            .filter(|family| family.name() == name)
            .flat_map(|family| family.get_metric().iter())
            .flat_map(|metric| metric.get_label().iter())
            .filter(|l| l.name() == label)
            .map(|l| l.value().to_string())
            .collect()
    };

    let digests = labels("mariadb_perf_schema_digest_latency_seconds", "digest");
    assert!(!digests.is_empty(), "no top digest was published");
    for digest in &digests {
        assert!(
            digest == "unknown"
                || (digest.len() == 32 && digest.bytes().all(|b| b.is_ascii_hexdigit())),
            "digest label is not a hash: {digest:?}"
        );
    }

    let mut info_digests = labels("mariadb_perf_schema_digest_info", "digest");
    let mut latency_digests = digests.clone();
    info_digests.sort();
    latency_digests.sort();
    assert_eq!(
        info_digests, latency_digests,
        "every top digest has its text"
    );
    for text in labels("mariadb_perf_schema_digest_info", "digest_text") {
        assert!(
            text.chars().count() <= 120,
            "digest_text not truncated: {text:?}"
        );
    }
    Ok(())
}
