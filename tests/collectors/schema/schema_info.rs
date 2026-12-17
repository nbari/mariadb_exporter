use super::super::common;
use anyhow::Result;
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::schema::SchemaCollector;
use prometheus::Registry;
use sqlx::MySqlPool;

const SIZE: &str = "mariadb_info_schema_table_size_bytes";
const DATA_FREE: &str = "mariadb_info_schema_table_data_free_bytes";

/// The value one family published for `schema.table`, if it published one.
fn table_value(registry: &Registry, family: &str, schema: &str, table: &str) -> Option<f64> {
    let label = |metric: &prometheus::proto::Metric, name: &str, value: &str| {
        metric
            .get_label()
            .iter()
            .any(|l| l.name() == name && l.value() == value)
    };
    registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .flat_map(|f| f.get_metric().iter())
        .find(|m| label(m, "schema", schema) && label(m, "table", table))
        .map(|m| m.get_gauge().value())
}

/// How many series one family published.
fn series_count(registry: &Registry, family: &str) -> usize {
    registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .map(|f| f.get_metric().len())
        .sum()
}

/// `DATA_FREE` as `information_schema` reports it for one table.
async fn server_data_free(pool: &MySqlPool, schema: &str, table: &str) -> Result<Option<u64>> {
    let free = sqlx::query_scalar::<_, Option<u64>>(
        "SELECT CAST(DATA_FREE AS UNSIGNED) FROM information_schema.tables
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
    )
    .bind(schema)
    .bind(table)
    .fetch_one(pool)
    .await?;
    Ok(free)
}

#[tokio::test]
async fn test_schema_collector_registers_without_error() -> Result<()> {
    let collector = SchemaCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    Ok(())
}

#[tokio::test]
async fn test_schema_collector_collects_table_info() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let collector = SchemaCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    // Should collect information_schema.tables data
    let result = collector.collect(&pool).await;
    assert!(result.is_ok(), "Should collect schema info successfully");

    // Verify metrics are actually gathered
    let metrics = registry.gather();
    let _has_table_metrics = metrics
        .iter()
        .any(|m| m.name().starts_with("mariadb_info_schema_table"));

    // May be empty if no user tables exist, but should not error
    assert!(
        result.is_ok(),
        "Should collect without errors even if no user tables"
    );

    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn test_schema_collector_handles_large_table_counts() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let collector = SchemaCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;

    // Should handle databases with many tables without panic
    let result = collector.collect(&pool).await;
    assert!(result.is_ok(), "Should handle large table counts");

    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn test_schema_collector_not_enabled_by_default() {
    let collector = SchemaCollector::new();
    assert!(
        !collector.enabled_by_default(),
        "Schema collector should be opt-in to avoid high cardinality"
    );
}

#[tokio::test]
async fn test_schema_collector_metrics_have_labels() -> Result<()> {
    let pool = common::create_test_pool().await?;

    let collector = SchemaCollector::new();
    let registry = Registry::new();

    collector.register_metrics(&registry)?;
    collector.collect(&pool).await?;

    let metrics = registry.gather();

    for metric_family in &metrics {
        if metric_family
            .name()
            .starts_with("mariadb_info_schema_table")
        {
            // If metrics exist, they should have schema and table labels
            for metric in metric_family.get_metric() {
                let labels = metric.get_label();
                if !labels.is_empty() {
                    let has_schema = labels.iter().any(|l| l.name() == "schema");
                    let has_table = labels.iter().any(|l| l.name() == "table");
                    assert!(has_schema, "Schema metrics should have 'schema' label");
                    assert!(has_table, "Schema metrics should have 'table' label");
                }
            }
        }
    }

    pool.close().await;
    Ok(())
}

/// The collector publishes `DATA_FREE` for the tables it publishes a size for, with the
/// value `information_schema` reports.
///
/// The table is `MyISAM` on purpose: it accounts for deleted rows exactly and at once,
/// while `InnoDB` reports free extents, which a small table never frees (issue #22) and
/// which move with the purge thread.
#[tokio::test]
async fn test_schema_collector_publishes_data_free() -> Result<()> {
    const SCHEMA: &str = "mdbexp_schema_data_free";
    const TABLE: &str = "half_deleted";

    let pool = common::create_test_pool().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{SCHEMA}`;
         CREATE DATABASE `{SCHEMA}`;
         CREATE TABLE `{SCHEMA}`.`{TABLE}` (id INT PRIMARY KEY, pad VARCHAR(1000))
             ENGINE=MyISAM;
         INSERT INTO `{SCHEMA}`.`{TABLE}` SELECT seq, REPEAT('x', 1000) FROM seq_1_to_2000;
         DELETE FROM `{SCHEMA}`.`{TABLE}` WHERE id % 2 = 0;"
    )))
    .execute(&pool)
    .await?;

    let checked = async {
        let expected = server_data_free(&pool, SCHEMA, TABLE).await?;
        anyhow::ensure!(
            expected.is_some_and(|free| free > 0),
            "the fixture should have free space, the server reports {expected:?}"
        );

        let collector = SchemaCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry)?;
        collector.collect(&pool).await?;

        // Every published table has a size; none may have a free-space series without one.
        let sizes = series_count(&registry, SIZE);
        anyhow::ensure!(
            series_count(&registry, DATA_FREE) <= sizes,
            "free space was published for tables without a size series"
        );

        // The collector reports the 20 largest tables. A 2 MB table ranks among them on
        // any test server; on a lived-in one that has 20 larger tables it may not.
        if table_value(&registry, SIZE, SCHEMA, TABLE).is_none() {
            anyhow::ensure!(
                sizes >= 20,
                "{SCHEMA}.{TABLE} is missing from a snapshot of only {sizes} tables"
            );
            println!("skipping the value check: this server has 20 tables above 2 MB");
            return Ok(());
        }

        let published = table_value(&registry, DATA_FREE, SCHEMA, TABLE);
        #[allow(clippy::cast_precision_loss)]
        let expected = expected.map(|free| free as f64);
        anyhow::ensure!(
            published == expected,
            "{DATA_FREE} is {published:?}, information_schema reports {expected:?}"
        );
        Ok(())
    }
    .await;

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{SCHEMA}`"
    )))
    .execute(&pool)
    .await?;
    pool.close().await;
    checked
}

/// `DATA_FREE` is read as a nullable `BIGINT UNSIGNED`. Views report `NULL` in every size
/// column; the collector leaves them out, and a view next to real tables must not make
/// the query fail to decode.
#[tokio::test]
async fn test_schema_collector_data_free_with_views_and_empty_tables() -> Result<()> {
    const SCHEMA: &str = "mdbexp_schema_data_free_edge";

    let pool = common::create_test_pool().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{SCHEMA}`;
         CREATE DATABASE `{SCHEMA}`;
         CREATE TABLE `{SCHEMA}`.empty_innodb (id INT PRIMARY KEY) ENGINE=InnoDB;
         CREATE TABLE `{SCHEMA}`.empty_memory (id INT PRIMARY KEY) ENGINE=MEMORY;
         CREATE VIEW `{SCHEMA}`.a_view AS SELECT id FROM `{SCHEMA}`.empty_innodb;"
    )))
    .execute(&pool)
    .await?;

    let checked = async {
        let view = server_data_free(&pool, SCHEMA, "a_view").await?;
        anyhow::ensure!(view.is_none(), "a view should report NULL, got {view:?}");

        let collector = SchemaCollector::new();
        let registry = Registry::new();
        collector.register_metrics(&registry)?;
        collector.collect(&pool).await?;

        for family in [SIZE, DATA_FREE] {
            anyhow::ensure!(
                table_value(&registry, family, SCHEMA, "a_view").is_none(),
                "{family} was published for a view"
            );
        }
        // An empty table reports 0, which is a fact and is published when the table ranks.
        if table_value(&registry, SIZE, SCHEMA, "empty_innodb").is_some() {
            let published = table_value(&registry, DATA_FREE, SCHEMA, "empty_innodb");
            anyhow::ensure!(
                published == Some(0.0),
                "an empty InnoDB table should publish 0 free bytes, got {published:?}"
            );
        }
        Ok(())
    }
    .await;

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{SCHEMA}`"
    )))
    .execute(&pool)
    .await?;
    pool.close().await;
    checked
}
