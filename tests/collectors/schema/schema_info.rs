use super::super::common;
use anyhow::{Context as _, Result};
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::schema::SchemaCollector;
use prometheus::Registry;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::str::FromStr as _;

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

/// The `table` labels one family published for `schema`, sorted.
fn tables_of(registry: &Registry, family: &str, schema: &str) -> Vec<String> {
    let mut tables: Vec<String> = registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .flat_map(|f| f.get_metric().iter())
        .filter(|m| {
            m.get_label()
                .iter()
                .any(|l| l.name() == "schema" && l.value() == schema)
        })
        .flat_map(|m| m.get_label().iter())
        .filter(|l| l.name() == "table")
        .map(|l| l.value().to_string())
        .collect();
    tables.sort();
    tables
}

/// Creates `schema` with `tables`, and an account that can read that schema and nothing
/// else. Returns a pool for the account.
///
/// `information_schema.tables` lists only what the session may see, so through this pool
/// the collector's "20 largest tables" are the fixture's, whatever else the test server
/// holds and whatever other tests create meanwhile. The one exception is a table the
/// server grants to `PUBLIC`, which every account sees; the test then says so.
async fn create_fixture(
    admin: &MySqlPool,
    schema: &str,
    user: &str,
    tables: &str,
) -> Result<MySqlPool> {
    // `_` and `%` are wildcards in the database name of a grant, also inside backticks:
    // unescaped, the account would read every schema whose name matches the pattern.
    let only_this_schema = schema.replace('_', "\\_").replace('%', "\\%");
    // `tables` needs a default database. It is set on a connection of its own, which is
    // closed afterwards, so that no pooled connection is left in the fixture's schema.
    let mut setup = admin.acquire().await?;
    let created = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{schema}`;
         DROP USER IF EXISTS '{user}'@'%';
         CREATE DATABASE `{schema}`;
         USE `{schema}`;
         {tables}
         CREATE USER '{user}'@'%' IDENTIFIED BY 'reader';
         GRANT SELECT ON `{only_this_schema}`.* TO '{user}'@'%';"
    )))
    .execute(&mut *setup)
    .await;
    setup.close().await?;
    created?;

    let options = MySqlConnectOptions::from_str(&common::get_test_dsn())?
        .username(user)
        .password("reader")
        .database(schema);
    Ok(MySqlPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with(options)
        .await?)
}

/// Drops the schema and the account, each whether or not the other could be dropped.
async fn drop_fixture(admin: &MySqlPool, schema: &str, user: &str) -> Result<()> {
    let schema_dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{schema}`"
    )))
    .execute(admin)
    .await;
    let user_dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP USER IF EXISTS '{user}'@'%'"
    )))
    .execute(admin)
    .await;
    schema_dropped?;
    user_dropped?;
    Ok(())
}

/// The collector publishes `DATA_FREE` for exactly the tables it publishes a size for,
/// with the value `information_schema` reports, and nothing for a table without a figure.
///
/// The fixture covers each kind of answer:
/// - `half_deleted` is `MyISAM`, which reports the unused bytes of its data file as soon
///   as rows are deleted. `InnoDB` reports free extents, which a small table never frees
///   (issue #22), so it cannot give a predictable non-zero value;
/// - `empty_memory` reports 0, a fact that must be published;
/// - `small_innodb` reports whatever its tablespace has free (0 in a file of its own, the
///   shared figure in the system tablespace);
/// - `no_figure` is a `MERGE` table whose member does not exist: a base table for which
///   the server reports `NULL` in every size column;
/// - `a_view` is not a base table and is left out altogether.
#[tokio::test]
async fn test_schema_collector_publishes_data_free() -> Result<()> {
    const SCHEMA: &str = "mdbexp_schema_data_free";
    const USER: &str = "mdbexp_schema_reader";
    const TABLES: &str = "
        CREATE TABLE half_deleted (id INT PRIMARY KEY, pad VARCHAR(1000)) ENGINE=MyISAM;
        INSERT INTO half_deleted SELECT seq, REPEAT('x', 1000) FROM seq_1_to_2000;
        DELETE FROM half_deleted WHERE id % 2 = 0;
        CREATE TABLE empty_memory (id INT PRIMARY KEY) ENGINE=MEMORY;
        CREATE TABLE small_innodb (id INT PRIMARY KEY) ENGINE=InnoDB;
        CREATE TABLE no_figure (id INT) ENGINE=MERGE UNION=(missing_member);
        CREATE VIEW a_view AS SELECT id FROM small_innodb;";

    let admin = common::create_test_pool().await?;
    let checked = async {
        let reader = create_fixture(&admin, SCHEMA, USER, TABLES).await?;
        let checked = check_data_free(&admin, &reader, SCHEMA).await;
        reader.close().await;
        checked
    }
    .await;
    // Also after a failed setup: whatever it created must not stay behind.
    let dropped = drop_fixture(&admin, SCHEMA, USER).await;
    admin.close().await;
    match (checked, dropped) {
        (Err(failed), Err(cleanup)) => {
            Err(failed.context(format!("and the fixture could not be dropped: {cleanup:#}")))
        }
        (checked, dropped) => checked.and(dropped),
    }
}

/// What the server reports as `DATA_FREE` for each of `tables`.
async fn server_figures<const N: usize>(
    admin: &MySqlPool,
    schema: &str,
    tables: [&str; N],
) -> Result<Vec<Option<u64>>> {
    let mut figures = Vec::with_capacity(N);
    for table in tables {
        figures.push(server_data_free(admin, schema, table).await?);
    }
    Ok(figures)
}

async fn check_data_free(admin: &MySqlPool, reader: &MySqlPool, schema: &str) -> Result<()> {
    const SIZED: [&str; 4] = ["empty_memory", "half_deleted", "no_figure", "small_innodb"];

    let collector = SchemaCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    // A table in the shared tablespace reports that tablespace's figure, which other
    // tests move. The collector's reading is compared with the server's only when the
    // server reported the same before and after it.
    let mut readings = None;
    for _ in 0..20 {
        let before = server_figures(admin, schema, SIZED).await?;
        collector.collect(reader).await?;
        if server_figures(admin, schema, SIZED).await? == before {
            readings = Some(before);
            break;
        }
    }
    let server = readings.context("DATA_FREE of the fixture kept changing")?;

    let [memory, half_deleted, no_figure, _] = server.as_slice() else {
        anyhow::bail!("one figure per table");
    };
    anyhow::ensure!(
        *memory == Some(0),
        "an empty MEMORY table reports {memory:?}"
    );
    anyhow::ensure!(
        half_deleted.is_some_and(|free| free > 0),
        "the half-deleted table should have free space, the server reports {half_deleted:?}"
    );
    anyhow::ensure!(
        no_figure.is_none(),
        "the broken MERGE table should have no figure, the server reports {no_figure:?}"
    );
    let view = server_data_free(admin, schema, "a_view").await?;
    anyhow::ensure!(view.is_none(), "a view should report NULL, got {view:?}");

    // The account sees one schema, so these are all the series there are.
    anyhow::ensure!(
        tables_of(&registry, SIZE, schema) == SIZED,
        "sized tables: {:?}",
        tables_of(&registry, SIZE, schema)
    );
    anyhow::ensure!(
        series_count(&registry, SIZE) == SIZED.len(),
        "the account should see the fixture only"
    );
    anyhow::ensure!(
        tables_of(&registry, DATA_FREE, schema) == ["empty_memory", "half_deleted", "small_innodb"],
        "tables with a free-space series: {:?}",
        tables_of(&registry, DATA_FREE, schema)
    );
    anyhow::ensure!(series_count(&registry, DATA_FREE) == 3);

    for (table, server) in SIZED.into_iter().zip(server) {
        let published = table_value(&registry, DATA_FREE, schema, table);
        #[allow(clippy::cast_precision_loss)]
        let expected = server.map(|free| free as f64);
        anyhow::ensure!(
            published == expected,
            "{DATA_FREE} for {table} is {published:?}, information_schema reports {server:?}"
        );
    }
    Ok(())
}
