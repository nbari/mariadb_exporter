//! The exporter follows the server version across an upgrade without a restart.
//!
//! The version is process-wide state, so this is its own test binary.

mod common;

use anyhow::Result;
use mariadb_exporter::collectors::{
    config::CollectorConfig,
    registry::CollectorRegistry,
    util::{get_mariadb_version, parse_mariadb_version, set_mariadb_version},
};

/// The version was once detected only while it was unset, so after an in-place upgrade
/// the exporter kept the old one, and the replication probe its version gates, until a
/// restart. Every scrape now reads it.
#[tokio::test]
async fn a_scrape_replaces_a_stale_server_version() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let actual: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(&pool)
        .await?;

    // As if the exporter had started against an older server at this address.
    set_mariadb_version(100_500);

    let registry = CollectorRegistry::new(&CollectorConfig::new());
    let scraped = registry.collect_all(&pool).await;
    pool.close().await;
    scraped?;

    assert_eq!(get_mariadb_version(), parse_mariadb_version(&actual));
    Ok(())
}
