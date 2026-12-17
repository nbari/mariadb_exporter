//! Integration tests for the `activity` collector that need no particular sessions.
//!
//! What the collector says about sessions in a known state (an open transaction, a
//! statement behind a metadata lock, the exporter's own sessions) is checked in
//! `tests/activity_sessions.rs`, a test binary of its own: it counts sessions, and the
//! tests of this binary open and close theirs all the time.

use super::super::common;
use anyhow::Result;
use mariadb_exporter::collectors::activity::{ActivityCollector, TRANSACTION_AGES};
use mariadb_exporter::collectors::{Collector, all_factories};
use prometheus::Registry;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::str::FromStr as _;

const SESSIONS: &str = "mariadb_info_schema_processlist_sessions";
const SESSIONS_BY_USER: &str = "mariadb_info_schema_processlist_sessions_by_user";
const LONGEST_STATEMENT: &str = "mariadb_info_schema_processlist_longest_statement_seconds";
const TRANSACTIONS: &str = "mariadb_info_schema_innodb_trx_transactions";
const OLDEST_TRANSACTION: &str = "mariadb_info_schema_innodb_trx_oldest_transaction_seconds";
const TRANSACTIONS_OLDER_THAN: &str = "mariadb_info_schema_innodb_trx_transactions_older_than";
const IDLE_IN_TRANSACTION: &str = "mariadb_info_schema_innodb_trx_idle_sessions";

const FAMILIES: [&str; 7] = [
    SESSIONS,
    SESSIONS_BY_USER,
    LONGEST_STATEMENT,
    TRANSACTIONS,
    OLDEST_TRANSACTION,
    TRANSACTIONS_OLDER_THAN,
    IDLE_IN_TRANSACTION,
];

/// The state classes the collector may publish.
const STATE_CLASSES: [&str; 8] = [
    "none",
    "waiting_for_metadata_lock",
    "waiting_for_table_lock",
    "waiting_for_backup_lock",
    "waiting_other",
    "user_sleep",
    "user_lock",
    "other",
];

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
async fn test_activity_collector_is_registered_in_the_factory() {
    let factories = all_factories();
    assert!(
        factories.iter().any(|(name, _)| *name == "activity"),
        "--collector.activity must resolve through all_factories()"
    );
    let collector = ActivityCollector::new();
    assert_eq!(collector.name(), "activity");
    assert!(
        !collector.enabled_by_default(),
        "the collector publishes account names and must be opt-in"
    );
}

#[tokio::test]
async fn test_activity_collector_registers_without_error() -> Result<()> {
    let collector = ActivityCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    assert!(
        collector.register_metrics(&registry).is_err(),
        "registering twice must be refused, not silently doubled"
    );
    Ok(())
}

/// Against the test server as it is, whoever is connected: no error, the families that
/// have a value whatever the sessions are, and nothing outside the fixed label sets.
#[tokio::test]
async fn test_activity_collector_collects_from_the_test_server() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let collector = ActivityCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    collector.collect(&pool).await?;
    pool.close().await;

    for (family, expected) in [
        (LONGEST_STATEMENT, 1),
        (OLDEST_TRANSACTION, 1),
        (IDLE_IN_TRANSACTION, 1),
        (TRANSACTIONS_OLDER_THAN, TRANSACTION_AGES.len()),
    ] {
        assert_eq!(samples(&registry, family).len(), expected, "{family}");
    }
    // The four states the server has, and `other` only if it reported a fifth.
    let transactions = samples(&registry, TRANSACTIONS);
    assert!((4..=5).contains(&transactions.len()), "{transactions:?}");
    for family in FAMILIES {
        for (labels, value) in samples(&registry, family) {
            assert!(value >= 0.0, "{family}{labels:?} = {value}");
        }
    }
    for (labels, _) in samples(&registry, SESSIONS) {
        let state = labels
            .iter()
            .find(|(name, _)| name == "state")
            .map(|(_, value)| value.as_str());
        assert!(
            state.is_some_and(|state| STATE_CLASSES.contains(&state)),
            "a state outside the fixed set: {labels:?}"
        );
    }
    assert!(samples(&registry, SESSIONS_BY_USER).len() <= 20);
    Ok(())
}

/// Without `PROCESS` the process list holds the account's own sessions only. Counting
/// those would understate everything, so the collector publishes nothing, and takes back
/// what it published while it could still see.
#[tokio::test]
async fn test_activity_collector_publishes_nothing_without_the_process_privilege() -> Result<()> {
    const USER: &str = "mdbexp_activity_noproc";

    let admin = common::create_test_pool().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP USER IF EXISTS '{USER}'@'%'; CREATE USER '{USER}'@'%' IDENTIFIED BY 'noproc';"
    )))
    .execute(&admin)
    .await?;

    let checked = async {
        let options = MySqlConnectOptions::from_str(&common::get_test_dsn())?
            .username(USER)
            .password("noproc")
            .database("information_schema");
        let pool = MySqlPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(options)
            .await?;

        let collector = ActivityCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry)?;
        // What an earlier scrape, with the privilege, would have left.
        collector
            .sessions()
            .with_label_values(&["Query", "other"])
            .set(3);
        collector
            .transactions()
            .with_label_values(&["running"])
            .set(2);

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
async fn test_activity_collector_keeps_its_snapshot_on_a_query_error() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let collector = ActivityCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector
        .sessions()
        .with_label_values(&["Query", "waiting_for_metadata_lock"])
        .set(4);

    pool.close().await;
    assert!(
        collector.collect(&pool).await.is_err(),
        "a closed pool must be reported as an error"
    );
    let kept = samples(&registry, SESSIONS);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(
        kept.iter()
            .all(|(_, value)| (value - 4.0).abs() < f64::EPSILON)
    );
    Ok(())
}
