#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]
#![allow(clippy::panic)]

use mariadb_exporter::collectors::util::set_base_connect_options_from_dsn;
use mariadb_exporter::collectors::{
    COLLECTOR_NAMES, config::CollectorConfig, registry::CollectorRegistry,
};
use secrecy::SecretString;

#[path = "support/test_dsn.rs"]
mod test_dsn;
use sqlx::mysql::MySqlPoolOptions;
use std::collections::HashSet;
use std::env;
use std::time::Duration;
#[path = "common/containers.rs"]
mod containers;

#[tokio::test]
async fn metrics_smoke_includes_optional_collectors() -> anyhow::Result<()> {
    // If CI provides a DSN (service container), use it; otherwise spin up a testcontainer.
    if env::var_os("MARIADB_EXPORTER_DSN").is_some() {
        let dsn = test_dsn::test_dsn();
        let pool = connect_with_candidates_from_dsn(&dsn).await?;
        set_base_connect_options_from_dsn(&SecretString::from(dsn))?;
        return run_assertions(pool, &[]).await;
    }

    let test = "metrics_smoke_includes_optional_collectors";
    let Some(runtime) = containers::Runtime::for_test(test)? else {
        return Ok(());
    };
    let container = match runtime.start("11.3", &[], &[]).await {
        Ok(container) => container,
        Err(error) => return containers::container_start_failed(test, &error),
    };
    let pool = container.pool("mysql").await?;
    set_base_connect_options_from_dsn(&SecretString::from(container.dsn("mysql")))?;
    run_assertions(pool, &[]).await
}

async fn connect_with_candidates_from_dsn(dsn: &str) -> anyhow::Result<sqlx::MySqlPool> {
    let base = url::Url::parse(dsn)?;
    let mut last_err = None;
    let mut tried = Vec::new();
    let mut candidates = HashSet::new();

    if let Ok(pass) = env::var("MARIADB_ROOT_PASSWORD") {
        candidates.insert(pass);
    }
    if let Ok(pass) = env::var("MARIADB_PASSWORD") {
        candidates.insert(pass);
    }
    candidates.insert("root".to_string());
    candidates.insert("test".to_string());
    candidates.insert(String::new());

    for pass in candidates {
        let mut url = base.clone();
        if pass.is_empty() {
            url.set_password(None).ok();
        } else {
            url.set_password(Some(&pass)).ok();
        }
        let dsn_try = url.to_string();
        tried.push(dsn_try.clone());

        match MySqlPoolOptions::new()
            .min_connections(1)
            .max_connections(3)
            .acquire_timeout(Duration::from_secs(20))
            .connect(&dsn_try)
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(e) => last_err = Some(e),
        }
    }

    Err(anyhow::anyhow!(
        "Failed to connect using candidates: {tried:?}, last error: {last_err:?}"
    ))
}

async fn run_assertions(pool: sqlx::MySqlPool, extra_needles: &[&str]) -> anyhow::Result<()> {
    let config = CollectorConfig::new().with_enabled(
        &COLLECTOR_NAMES
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
    );
    let registry = CollectorRegistry::new(&config);

    // First scrape - establishes the count
    let first_metrics = registry.collect_all(&pool).await?;
    let first_samples = first_metrics
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .count();

    // Second scrape - the count from first scrape is now visible
    let metrics = registry.collect_all(&pool).await?;
    let samples: Vec<&str> = metrics
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .collect();

    let mut needles = vec![
        // Core availability/version
        "mariadb_up",
        "mariadb_version_info",
        // Core status gauges
        "mariadb_global_status_threads_connected",
        "mariadb_global_status_questions",
        "mariadb_innodb_buffer_pool_pages_data",
        // Exporter self-metrics
        "mariadb_exporter_collector_scrape_duration_seconds_bucket",
        "mariadb_exporter_metrics_total",
    ];
    needles.extend_from_slice(extra_needles);

    for needle in needles {
        assert!(
            samples.iter().any(|line| line.starts_with(needle)),
            "metrics output should contain a sample for {needle}"
        );
    }

    // Verify mariadb_exporter_metrics_total matches prior scrape count
    // Note: due to eventual consistency, the reported count is from the PREVIOUS scrape
    let reported_count = samples
        .iter()
        .find(|line| line.starts_with("mariadb_exporter_metrics_total"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<usize>().ok())
        .expect("mariadb_exporter_metrics_total should have a valid count");

    assert_eq!(
        first_samples, reported_count,
        "mariadb_exporter_metrics_total ({reported_count}) should match previous sample count ({first_samples})"
    );

    Ok(())
}
