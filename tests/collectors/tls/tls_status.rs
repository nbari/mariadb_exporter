use super::super::common;
use anyhow::Result;
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::tls::TlsCollector;
use prometheus::Registry;

#[tokio::test]
async fn test_tls_collector_registers_without_error() -> Result<()> {
    let collector = TlsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    Ok(())
}

#[tokio::test]
async fn test_tls_collector_collects_metrics() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let collector = TlsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    // Collect metrics
    let result = collector.collect(&pool).await;
    assert!(result.is_ok(), "Collector should succeed");

    // Get metrics
    let metrics = registry.gather();
    let metric_names: Vec<String> = metrics.iter().map(|m| m.name().to_string()).collect();

    // Verify the base metric is always present (indicates SSL configured or not)
    assert!(
        metric_names.contains(&"mariadb_ssl_server_configured".to_string()),
        "Should have ssl_server_configured metric"
    );

    // Note: Other SSL metrics (version_info, cert timestamps) are only present when SSL is actually configured
    // The test passes as long as collection succeeds and the base metric exists

    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn test_tls_collector_handles_no_tls() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let collector = TlsCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    // Should not panic on servers without TLS configured
    let result = collector.collect(&pool).await;
    assert!(
        result.is_ok(),
        "Collector should handle servers without TLS gracefully"
    );

    pool.close().await;
    Ok(())
}

/// Appends an `ssl-mode` to the test DSN.
fn dsn_with_ssl_mode(mode: &str) -> String {
    let dsn = common::get_test_dsn();
    let separator = if dsn.contains('?') { '&' } else { '?' };
    format!("{dsn}{separator}ssl-mode={mode}")
}

fn has_family(registry: &Registry, name: &str) -> bool {
    registry.gather().iter().any(|family| family.name() == name)
}

fn configured(registry: &Registry) -> Option<f64> {
    registry
        .gather()
        .iter()
        .find(|family| family.name() == "mariadb_ssl_server_configured")
        .and_then(|family| family.get_metric().first())
        .map(|metric| metric.get_gauge().value())
}

/// Over a plaintext connection the server's TLS support still comes from `@@have_ssl`,
/// and the connection-scoped version and certificate dates are absent rather than zero.
/// The collector once read `Ssl_version` alone, so a plaintext DSN reported TLS as off.
#[tokio::test]
async fn test_tls_plaintext_connection_reports_server_support_only() -> Result<()> {
    let pool = sqlx::MySqlPool::connect(&dsn_with_ssl_mode("DISABLED")).await?;
    let have_ssl: String = sqlx::query_scalar("SELECT @@have_ssl")
        .fetch_one(&pool)
        .await?;

    let collector = TlsCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;
    pool.close().await;
    collected?;

    let expected = if have_ssl == "YES" { 1.0 } else { 0.0 };
    assert_eq!(
        configured(&registry),
        Some(expected),
        "@@have_ssl = {have_ssl}"
    );
    assert!(!has_family(&registry, "mariadb_ssl_cert_not_after_seconds"));
    assert!(!has_family(&registry, "mariadb_ssl_version_info"));
    Ok(())
}

/// Over a TLS connection the certificate expiry and the version are published.
#[tokio::test]
async fn test_tls_connection_publishes_certificate_dates() -> Result<()> {
    let probe = common::create_test_pool().await?;
    let have_ssl: String = sqlx::query_scalar("SELECT @@have_ssl")
        .fetch_one(&probe)
        .await?;
    probe.close().await;
    if have_ssl != "YES" {
        println!("server has no TLS (@@have_ssl = {have_ssl}), skipping");
        return Ok(());
    }

    let pool = sqlx::MySqlPool::connect(&dsn_with_ssl_mode("REQUIRED")).await?;
    let collector = TlsCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;
    pool.close().await;
    collected?;

    assert_eq!(configured(&registry), Some(1.0));
    assert!(has_family(&registry, "mariadb_ssl_cert_not_after_seconds"));
    assert!(has_family(&registry, "mariadb_ssl_version_info"));
    Ok(())
}
