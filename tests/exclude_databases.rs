//! `--exclude-databases` keeps the named schemas out of the schema collector.
//!
//! The exclusion list is process-wide and can be set only once, so this is its own test
//! binary. It creates two throwaway schemas on the test server and drops them afterwards.

mod common;

use anyhow::Result;
use mariadb_exporter::collectors::{
    Collector, schema::SchemaCollector, util::set_excluded_databases,
};
use prometheus::Registry;

const KEPT: &str = "mdbexp_exclude_kept";
const EXCLUDED: &str = "mdbexp_exclude_skipped";

async fn create_schemas(pool: &sqlx::MySqlPool) -> Result<()> {
    for schema in [KEPT, EXCLUDED] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE IF NOT EXISTS {schema};
             CREATE TABLE IF NOT EXISTS {schema}.probe (id INT PRIMARY KEY);"
        )))
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn drop_schemas(pool: &sqlx::MySqlPool) -> Result<()> {
    for schema in [KEPT, EXCLUDED] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {schema}"
        )))
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn excluded_databases_are_left_out_of_the_schema_collector() -> Result<()> {
    set_excluded_databases(vec![EXCLUDED.to_string()]);

    let pool = common::create_test_pool().await?;
    create_schemas(&pool).await?;

    let collector = SchemaCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;

    drop_schemas(&pool).await?;
    pool.close().await;
    collected?;

    let schemas: Vec<String> = registry
        .gather()
        .iter()
        .filter(|family| family.name() == "mariadb_info_schema_table_size_bytes")
        .flat_map(|family| family.get_metric().iter())
        .flat_map(|metric| metric.get_label().iter())
        .filter(|label| label.name() == "schema")
        .map(|label| label.value().to_string())
        .collect();

    assert!(
        !schemas.iter().any(|schema| schema == EXCLUDED),
        "an excluded schema was published: {schemas:?}"
    );
    // The collector reports the 20 largest tables, so on a busy server the empty probe
    // table may rank below that; only assert it when there is room for it.
    if schemas.len() < 20 {
        assert!(
            schemas.iter().any(|schema| schema == KEPT),
            "a schema that is not excluded is missing: {schemas:?}"
        );
    }
    Ok(())
}

/// The top-digest query gains a bound `NOT IN` clause when databases are excluded; it must
/// still run, and keep excluded schemas out of the `schema` label.
#[tokio::test]
async fn excluded_databases_are_left_out_of_the_top_digests() -> Result<()> {
    set_excluded_databases(vec![EXCLUDED.to_string()]);

    let pool = common::create_test_pool().await?;
    let collector = mariadb_exporter::collectors::statements::StatementsCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;
    pool.close().await;
    collected?;

    let published_excluded = registry
        .gather()
        .iter()
        .flat_map(|family| family.get_metric().iter())
        .flat_map(|metric| metric.get_label().iter())
        .any(|label| label.name() == "schema" && label.value() == EXCLUDED);
    assert!(!published_excluded, "an excluded schema was published");
    Ok(())
}
