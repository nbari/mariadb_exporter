//! `--exclude-databases` keeps the named schemas out of the schema, auto-increment, index
//! usage and statements collectors, matching names exactly and case-sensitively.
//!
//! The exclusion list is process-wide and can be set only once, so this is its own test
//! binary. The schema half creates and drops throwaway schemas on the test server; the
//! digest half seeds statement digests, so it runs on a disposable container of its own
//! and never touches the test server's statistics. The index usage collector is checked
//! there too: that server has a source of reads whatever the test server is set up with,
//! and holds no other schema.

mod common;

use anyhow::Result;
use mariadb_exporter::collectors::{
    Collector, auto_increment::AutoIncrementCollector, index_usage::IndexUsageCollector,
    schema::SchemaCollector, statements::StatementsCollector, util::set_excluded_databases,
};
use prometheus::Registry;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::fmt::Write as _;
use std::str::FromStr as _;

const KEPT: &str = "mdbexp_exclude_kept";
const EXCLUDED: &str = "mdbexp_exclude_skipped";
/// Differs from [`EXCLUDED`] only in case, so it must be kept.
const KEPT_CASE: &str = "Mdbexp_Exclude_Skipped";

async fn create_schemas(pool: &MySqlPool, schemas: &[&str]) -> Result<()> {
    for schema in schemas {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE IF NOT EXISTS `{schema}`;
             CREATE TABLE IF NOT EXISTS `{schema}`.probe (id INT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS `{schema}`.counted
                 (id TINYINT UNSIGNED AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=255;
             CREATE TABLE IF NOT EXISTS `{schema}`.indexed
                 (id INT PRIMARY KEY, v INT, KEY by_v (v)) ENGINE=InnoDB;"
        )))
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn drop_schemas(pool: &MySqlPool, schemas: &[&str]) -> Result<()> {
    for schema in schemas {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS `{schema}`"
        )))
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The `schema` label values one family published.
fn schema_labels(registry: &Registry, family_name: &str) -> Vec<String> {
    registry
        .gather()
        .iter()
        .filter(|family| family.name() == family_name)
        .flat_map(|family| family.get_metric().iter())
        .flat_map(|metric| metric.get_label().iter())
        .filter(|label| label.name() == "schema")
        .map(|label| label.value().to_string())
        .collect()
}

/// Runs a slow statement with `schema` as the default database, so it ranks among the
/// top digests under that schema.
async fn seed_digest(pool: &MySqlPool, schema: &str) -> Result<()> {
    let mut conn = pool.acquire().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("USE `{schema}`")))
        .execute(&mut *conn)
        .await?;
    // Text protocol: the digest table records it like any client statement.
    sqlx::raw_sql("SELECT SLEEP(0.3)")
        .execute(&mut *conn)
        .await?;
    // Leave the pool's connections in their default database.
    conn.close().await?;
    Ok(())
}

async fn check_tables(pool: &MySqlPool, case_sensitive: bool) -> Result<()> {
    let schema = SchemaCollector::new();
    let registry = Registry::new();
    schema.register_metrics(&registry)?;
    schema.collect(pool).await?;
    let tables = schema_labels(&registry, "mariadb_info_schema_table_size_bytes");

    assert!(
        !tables.iter().any(|s| s == EXCLUDED),
        "an excluded schema was published: {tables:?}"
    );
    // The collector reports the 20 largest tables, so on a busy server the empty probe
    // tables may rank below that; only assert them when there is room.
    if tables.len() < 20 {
        assert!(
            tables.iter().any(|s| s == KEPT),
            "{KEPT} missing: {tables:?}"
        );
        if case_sensitive {
            assert!(
                tables.iter().any(|s| s == KEPT_CASE),
                "{KEPT_CASE} differs only in case and must be kept: {tables:?}"
            );
        }
    }

    Ok(())
}

const READER: &str = "mdbexp_exclude_reader";

/// A pool for an account that can read `schemas` and nothing else.
///
/// `information_schema` lists only what the session may see, so the 20 columns the
/// auto-increment collector publishes are chosen among these schemas alone, whatever else
/// the test server holds.
async fn reader_of(admin: &MySqlPool, schemas: &[&str]) -> Result<MySqlPool> {
    let mut statements = format!(
        "DROP USER IF EXISTS '{READER}'@'%'; CREATE USER '{READER}'@'%' IDENTIFIED BY 'reader';"
    );
    for schema in schemas {
        // `_` and `%` are wildcards in the database name of a grant.
        let only_this_schema = schema.replace('_', "\\_").replace('%', "\\%");
        write!(
            statements,
            "GRANT SELECT ON `{only_this_schema}`.* TO '{READER}'@'%';"
        )?;
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(statements))
        .execute(admin)
        .await?;

    let options = MySqlConnectOptions::from_str(&common::get_test_dsn())?
        .username(READER)
        .password("reader")
        // The DSN's default database is not one the account may use.
        .database(KEPT);
    Ok(MySqlPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with(options)
        .await?)
}

/// `counted` has one value left in each schema. The reader sees these schemas only, so
/// every one of them that is not excluded must be published.
///
/// Reports through `Result`, not a panic, so that the caller still drops the schemas.
async fn check_auto_increment(reader: &MySqlPool, schemas: &[&str]) -> Result<()> {
    let collector = AutoIncrementCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector.collect(reader).await?;
    let mut published = schema_labels(&registry, "mariadb_info_schema_auto_increment_used_ratio");
    published.sort();

    let mut kept: Vec<String> = schemas
        .iter()
        .filter(|schema| **schema != EXCLUDED)
        .map(ToString::to_string)
        .collect();
    kept.sort();
    anyhow::ensure!(
        published == kept,
        "schemas published: {published:?}, expected all but {EXCLUDED}: {kept:?}"
    );
    Ok(())
}

/// In every schema `indexed` is read once by its primary key, and `indexed.by_v` never.
/// On a server that holds these schemas only, the indexes that are read and the ones that
/// are unused are exactly those of the schemas that are not excluded: listed by name, and
/// counted.
///
/// The read in the excluded schema matters: the source has counted it, and it must not
/// come back as a read of an index the collector has no name for.
async fn check_index_usage(pool: &MySqlPool, schemas: &[&str]) -> Result<()> {
    for schema in schemas {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT IGNORE INTO `{schema}`.indexed VALUES (1, 1);
             SELECT v FROM `{schema}`.indexed WHERE id = 1;"
        )))
        .execute(pool)
        .await?;
    }

    let collector = IndexUsageCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector.collect(pool).await?;

    let mut kept: Vec<String> = schemas
        .iter()
        .filter(|schema| **schema != EXCLUDED)
        .map(ToString::to_string)
        .collect();
    kept.sort();
    let mut read = schema_labels(&registry, "mariadb_index_usage_rows_read_total");
    read.sort();
    anyhow::ensure!(
        read == kept,
        "schemas with an index that is read: {read:?}, expected all but {EXCLUDED}: {kept:?}"
    );
    let mut published = schema_labels(&registry, "mariadb_index_usage_unused_index_size_bytes");
    published.sort();
    anyhow::ensure!(
        published == kept,
        "schemas with an unused index: {published:?}, expected all but {EXCLUDED}: {kept:?}"
    );

    let counted: Vec<f64> = registry
        .gather()
        .iter()
        .filter(|family| family.name() == "mariadb_index_usage_unused_indexes")
        .flat_map(|family| family.get_metric().iter())
        .map(|metric| metric.get_gauge().value())
        .collect();
    let expected = f64::from(u32::try_from(kept.len())?);
    anyhow::ensure!(
        counted == [expected],
        "unused indexes counted: {counted:?}, expected {expected}"
    );
    Ok(())
}

#[tokio::test]
async fn excluded_databases_are_left_out_of_table_metrics() -> Result<()> {
    set_excluded_databases(vec![EXCLUDED.to_string()]);

    let pool = common::create_test_pool().await?;
    // With lower_case_table_names set, names that differ only in case are one schema.
    let lower_case: u64 = sqlx::query_scalar("SELECT @@lower_case_table_names")
        .fetch_one(&pool)
        .await?;
    let case_sensitive = lower_case == 0;
    let schemas: &[&str] = if case_sensitive {
        &[KEPT, EXCLUDED, KEPT_CASE]
    } else {
        &[KEPT, EXCLUDED]
    };

    create_schemas(&pool, schemas).await?;
    let checked = check_tables(&pool, case_sensitive).await;
    let auto_increment = async {
        let reader = reader_of(&pool, schemas).await?;
        let checked = check_auto_increment(&reader, schemas).await;
        reader.close().await;
        checked
    }
    .await;
    let checked = checked.and(auto_increment);
    let user_dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP USER IF EXISTS '{READER}'@'%'"
    )))
    .execute(&pool)
    .await;
    drop_schemas(&pool, schemas).await?;
    pool.close().await;
    user_dropped?;
    checked
}

#[tokio::test]
async fn excluded_databases_are_left_out_of_top_digests_and_index_usage() -> Result<()> {
    set_excluded_databases(vec![EXCLUDED.to_string()]);

    let Some((_container, pool)) = common::containers::isolated_mariadb(
        "excluded_databases_are_left_out_of_top_digests_and_index_usage",
        &["--performance-schema=ON"],
    )
    .await?
    else {
        return Ok(());
    };
    let lower_case: u64 = sqlx::query_scalar("SELECT @@lower_case_table_names")
        .fetch_one(&pool)
        .await?;
    let case_sensitive = lower_case == 0;
    let schemas: &[&str] = if case_sensitive {
        &[KEPT, EXCLUDED, KEPT_CASE]
    } else {
        &[KEPT, EXCLUDED]
    };
    create_schemas(&pool, schemas).await?;
    for schema in schemas {
        seed_digest(&pool, schema).await?;
    }

    let statements = StatementsCollector::new();
    let registry = Registry::new();
    statements.register_metrics(&registry)?;
    statements.collect(&pool).await?;
    let digests = schema_labels(&registry, "mariadb_perf_schema_digest_latency_seconds");
    let index_usage = check_index_usage(&pool, schemas).await;
    pool.close().await;
    index_usage?;

    assert!(
        !digests.iter().any(|s| s == EXCLUDED),
        "an excluded schema was published in the top digests: {digests:?}"
    );
    assert!(
        digests.iter().any(|s| s == KEPT),
        "{KEPT} missing: {digests:?}"
    );
    if case_sensitive {
        assert!(
            digests.iter().any(|s| s == KEPT_CASE),
            "{KEPT_CASE} differs only in case and must be kept: {digests:?}"
        );
    }
    Ok(())
}
