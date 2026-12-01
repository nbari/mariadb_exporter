pub mod containers;

use anyhow::Result;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use std::net::TcpListener;
use std::time::Duration;
use tokio::time::sleep;

#[path = "../support/test_dsn.rs"]
pub mod test_dsn;

/// The test database DSN from the environment, or the local default.
///
/// Refuses, by panicking, a DSN that would connect to another machine; see
/// [`test_dsn::test_dsn`] for what counts and how a devcontainer opts out.
#[allow(dead_code)]
pub fn get_test_dsn() -> String {
    test_dsn::test_dsn()
}

/// Create a test database pool
#[allow(dead_code)]
pub async fn create_test_pool() -> Result<MySqlPool> {
    let dsn = get_test_dsn();

    let pool = MySqlPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&dsn)
        .await?;

    Ok(pool)
}

/// Get an available port for testing
#[allow(dead_code)]
// Failure to bind a test fixture's ephemeral port is a test setup failure.
#[allow(clippy::expect_used)]
pub fn get_available_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("Failed to bind to ephemeral port")
        .local_addr()
        .expect("Failed to get local address")
        .port()
}

/// Build test URL for HTTP requests
#[allow(dead_code)]
pub fn get_test_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Wait for server to be ready
#[allow(dead_code)]
pub async fn wait_for_server(port: u16, max_attempts: u32) -> bool {
    for _ in 0..max_attempts {
        if tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .is_ok()
        {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Start the exporter on a fresh port, retrying a few times when startup fails.
///
/// [`get_available_port`] releases its probe socket before returning, so another process
/// can claim the port in the gap before the exporter binds it. Rather than pinning that
/// race into every server test, treat a failed [`wait_for_server`] as a lost race and try
/// again on a new port.
#[allow(dead_code)]
pub async fn start_exporter_with_retry(
    dsn: secrecy::SecretString,
    config: mariadb_exporter::collectors::config::CollectorConfig,
) -> Result<(u16, tokio::task::JoinHandle<Result<()>>)> {
    const MAX_ATTEMPTS: u32 = 5;

    for _ in 1..=MAX_ATTEMPTS {
        let port = get_available_port();
        let handle = tokio::spawn({
            let dsn = dsn.clone();
            let config = config.clone();
            async move { mariadb_exporter::exporter::new(port, None, dsn, config).await }
        });

        if wait_for_server(port, 50).await {
            return Ok((port, handle));
        }

        handle.abort();
        // Let the aborted task release whatever it bound before the next attempt.
        sleep(Duration::from_millis(100)).await;
    }

    Err(anyhow::anyhow!(
        "exporter failed to start after {MAX_ATTEMPTS} attempts"
    ))
}

/// Check if a specific table exists
#[allow(dead_code)]
pub async fn table_exists(pool: &MySqlPool, schema: &str, table: &str) -> Result<bool> {
    let result: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM information_schema.tables 
         WHERE table_schema = ? AND table_name = ? LIMIT 1",
    )
    .bind(schema)
    .bind(table)
    .fetch_optional(pool)
    .await?;

    Ok(result.is_some())
}

/// Check if a plugin is installed
#[allow(dead_code)]
pub async fn plugin_installed(pool: &MySqlPool, plugin_name: &str) -> Result<bool> {
    let result: Option<(String,)> = sqlx::query_as(
        "SELECT plugin_name FROM information_schema.plugins WHERE plugin_name = ? AND plugin_status = 'ACTIVE'"
    )
    .bind(plugin_name)
    .fetch_optional(pool)
    .await?;

    Ok(result.is_some())
}

/// Check if a variable is enabled
#[allow(dead_code)]
pub async fn variable_enabled(pool: &MySqlPool, variable_name: &str) -> Result<bool> {
    let sql = "SELECT @@GLOBAL.{} AS value".replace("{}", variable_name);
    let result: Option<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_optional(pool)
        .await?;

    if let Some((value,)) = result {
        Ok(value.eq_ignore_ascii_case("ON") || value == "1")
    } else {
        Ok(false)
    }
}

/// Execute a query and ignore errors (useful for cleanup)
#[allow(dead_code)]
pub async fn execute_ignore_error(pool: &MySqlPool, query: &str) {
    let _ = sqlx::query(sqlx::AssertSqlSafe(query)).execute(pool).await;
}

/// Get `MariaDB` version
#[allow(dead_code)]
pub async fn get_mariadb_version(pool: &MySqlPool) -> Result<String> {
    let row: (String,) = sqlx::query_as("SELECT VERSION()").fetch_one(pool).await?;
    Ok(row.0)
}

/// Whether a `performance_schema` source is collecting: `performance_schema` on, and every
/// named consumer and instrument present and enabled. This is the condition the collectors
/// gate on; with `performance_schema` off (the stock image, as in CI) the tables exist but
/// stay empty, so tests may only expect metrics when this holds.
#[allow(dead_code)]
pub async fn performance_schema_source_collected(
    pool: &MySqlPool,
    consumers: &[&str],
    instruments: &[&str],
) -> Result<bool> {
    let enabled: i64 = sqlx::query_scalar("SELECT @@performance_schema")
        .fetch_one(pool)
        .await?;
    if enabled == 0 {
        return Ok(false);
    }
    for (table, names) in [
        ("setup_consumers", consumers),
        ("setup_instruments", instruments),
    ] {
        for name in names {
            let state: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT ENABLED FROM performance_schema.{table} WHERE NAME = ?"
            )))
            .bind(*name)
            .fetch_optional(pool)
            .await?;
            if !state.is_some_and(|value| value.eq_ignore_ascii_case("YES")) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether the server is collecting statement digests.
#[allow(dead_code)]
pub async fn statement_digests_collected(pool: &MySqlPool) -> Result<bool> {
    performance_schema_source_collected(pool, &["global_instrumentation", "statements_digest"], &[])
        .await
}
