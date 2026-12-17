//! Integration tests for the `auto_increment` collector.

use super::super::common;
use anyhow::{Context as _, Result};
use mariadb_exporter::collectors::auto_increment::{AutoIncrementCollector, MAX_COLUMNS};
use mariadb_exporter::collectors::{Collector, all_factories};
use prometheus::Registry;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::str::FromStr as _;

const USED_RATIO: &str = "mariadb_info_schema_auto_increment_used_ratio";

/// What the collector published: `table.column` to ratio, for the series of `schema`,
/// and the number of series in all.
fn published(registry: &Registry, schema: &str) -> (BTreeMap<String, f64>, usize) {
    let label = |metric: &prometheus::proto::Metric, name: &str| {
        metric
            .get_label()
            .iter()
            .find(|label| label.name() == name)
            .map_or_else(String::new, |label| label.value().to_string())
    };
    let families = registry.gather();
    let metrics: Vec<_> = families
        .iter()
        .filter(|family| family.name() == USED_RATIO)
        .flat_map(|family| family.get_metric().iter())
        .collect();
    let of_schema = metrics
        .iter()
        .filter(|metric| label(metric, "schema") == schema)
        .map(|metric| {
            (
                format!("{}.{}", label(metric, "table"), label(metric, "column")),
                metric.get_gauge().value(),
            )
        })
        .collect();
    (of_schema, metrics.len())
}

#[tokio::test]
async fn test_auto_increment_collector_is_registered_in_the_factory() {
    let factories = all_factories();
    assert!(
        factories.iter().any(|(name, _)| *name == "auto_increment"),
        "--collector.auto_increment must resolve through all_factories()"
    );
    let collector = AutoIncrementCollector::new();
    assert_eq!(collector.name(), "auto_increment");
    assert!(
        !collector.enabled_by_default(),
        "the collector reads every table's counter and must be opt-in"
    );
}

#[tokio::test]
async fn test_auto_increment_collector_registers_without_error() -> Result<()> {
    let collector = AutoIncrementCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    assert!(
        collector.register_metrics(&registry).is_err(),
        "registering twice must be refused, not silently doubled"
    );
    Ok(())
}

/// Against the test server as it is, whatever tables it holds: no error, at most
/// [`MAX_COLUMNS`] series, every ratio a share, and no system schema.
#[tokio::test]
async fn test_auto_increment_collector_collects_from_the_test_server() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let collector = AutoIncrementCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    collector.collect(&pool).await?;
    pool.close().await;

    let families = registry.gather();
    let metrics: Vec<_> = families
        .iter()
        .filter(|family| family.name() == USED_RATIO)
        .flat_map(|family| family.get_metric().iter())
        .collect();
    assert!(metrics.len() <= MAX_COLUMNS, "{} series", metrics.len());
    for metric in metrics {
        let ratio = metric.get_gauge().value();
        assert!((0.0..=1.0).contains(&ratio), "ratio {ratio}");
        let labels: Vec<_> = metric
            .get_label()
            .iter()
            .map(|label| (label.name(), label.value()))
            .collect();
        assert_eq!(
            labels.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["column", "schema", "table"]
        );
        assert!(
            !labels.iter().any(|(name, value)| *name == "schema"
                && ["mysql", "sys", "information_schema", "performance_schema"].contains(value)),
            "a system schema was published: {labels:?}"
        );
    }
    Ok(())
}

/// Creates `schema` and an account that can read that schema and nothing else, and
/// returns a pool for the account.
///
/// `information_schema` lists only what the session may see, so through this pool the
/// collector ranks the fixture's columns alone, whatever else the test server holds and
/// whatever other tests create meanwhile. The one exception is a table the server grants
/// to `PUBLIC`.
async fn create_fixture(admin: &MySqlPool, schema: &str, user: &str) -> Result<MySqlPool> {
    // `_` and `%` are wildcards in the database name of a grant, also inside backticks.
    let only_this_schema = schema.replace('_', "\\_").replace('%', "\\%");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{schema}`;
         DROP USER IF EXISTS '{user}'@'%';
         CREATE DATABASE `{schema}`;
         CREATE USER '{user}'@'%' IDENTIFIED BY 'reader';
         GRANT SELECT ON `{only_this_schema}`.* TO '{user}'@'%';"
    )))
    .execute(admin)
    .await?;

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

/// Runs `statements` with `schema` as the default database, on a connection of its own
/// that is closed afterwards, so that no pooled connection stays in that schema.
async fn run_in(admin: &MySqlPool, schema: &str, statements: &str) -> Result<()> {
    let mut connection = admin.acquire().await?;
    let ran = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("USE `{schema}`; {statements}")))
        .execute(&mut *connection)
        .await;
    connection.close().await?;
    ran?;
    Ok(())
}

/// One of each: every integer width, signed and unsigned, exhausted and untouched, and
/// the objects that have no counter to measure.
///
/// - `exhausted_tiny` and `exhausted_big` have handed out their last value: the insert
///   that follows fails, which the test checks before it trusts the ratio of 1;
/// - `last_big` and `last_big_unsigned` have one value left. A double cannot tell that
///   from none left, and the ratio must still be below 1: the test inserts into them;
/// - `cafe` and `café` are two tables that the collation of `information_schema` holds
///   for one name, with counters and types that must not be mixed up;
/// - `floating` has a `DOUBLE` counter, which has no last value to run into;
/// - `no_counter`, `a_sequence` and `a_view` have no `AUTO_INCREMENT` at all;
/// - `merged` is a MERGE table, whose counter reads 0: the counter that runs out is the
///   one of `merge_part` under it;
/// - `unreadable` is a MERGE table over a table that does not exist. The server cannot
///   open it and reports NULL for a table that does have such a column.
const TABLES: &str = "
    CREATE TABLE exhausted_tiny (id TINYINT UNSIGNED AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=255;
    INSERT INTO exhausted_tiny VALUES ();
    CREATE TABLE half_tiny (id TINYINT AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=64;
    CREATE TABLE half_small (seq_no SMALLINT UNSIGNED AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=32768;
    CREATE TABLE last_medium (id MEDIUMINT AUTO_INCREMENT PRIMARY KEY) ENGINE=MyISAM AUTO_INCREMENT=8388607;
    CREATE TABLE signed_int (id INT AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=2000000001;
    CREATE TABLE unsigned_int (id INT UNSIGNED ZEROFILL AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=2000000001;
    CREATE TABLE half_big (id BIGINT AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=4611686018427387905;
    CREATE TABLE exhausted_big (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY)
        AUTO_INCREMENT=18446744073709551614;
    INSERT INTO exhausted_big VALUES ();
    CREATE TABLE last_big (id BIGINT AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=9223372036854775807;
    CREATE TABLE last_big_unsigned (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY)
        AUTO_INCREMENT=18446744073709551614;
    CREATE TABLE `cafe` (id TINYINT UNSIGNED AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=129;
    CREATE TABLE `café` (id BIGINT AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=101;
    CREATE TABLE untouched (id INT AUTO_INCREMENT PRIMARY KEY, note VARCHAR(10));
    CREATE TABLE floating (id DOUBLE AUTO_INCREMENT PRIMARY KEY);
    CREATE TABLE no_counter (id INT PRIMARY KEY);
    CREATE TABLE merge_part (id INT AUTO_INCREMENT PRIMARY KEY) ENGINE=MyISAM AUTO_INCREMENT=1001;
    CREATE TABLE merged (id INT AUTO_INCREMENT, KEY (id))
        ENGINE=MRG_MyISAM UNION=(merge_part) INSERT_METHOD=LAST;
    CREATE TABLE unreadable (id INT AUTO_INCREMENT, KEY (id)) ENGINE=MRG_MyISAM UNION=(nowhere);
    CREATE SEQUENCE a_sequence;
    CREATE VIEW a_view AS SELECT id FROM untouched;";

/// Two tables whose names differ in case only, where the server tells such names apart.
const CASE_PAIR: &str = "
    CREATE TABLE Mixed_Case (id TINYINT UNSIGNED AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=52;
    CREATE TABLE mixed_case (id INT AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=2000000001;";

/// The columns of [`TABLES`] that have no value left.
const EXHAUSTED: [&str; 2] = ["exhausted_tiny.id", "exhausted_big.id"];

/// What [`TABLES`] must read as, from the counters and the ranges of the types, with
/// [`CASE_PAIR`] when the server keeps such tables apart.
fn expected_ratios(case_sensitive: bool) -> BTreeMap<String, f64> {
    let case_pair = [
        ("Mixed_Case.id", 51.0 / 255.0),
        ("mixed_case.id", 2_000_000_000.0 / 2_147_483_647.0),
    ];
    [
        ("exhausted_tiny.id", 1.0),
        ("half_tiny.id", 63.0 / 127.0),
        ("half_small.seq_no", 32_767.0 / 65_535.0),
        ("last_medium.id", 8_388_606.0 / 8_388_607.0),
        ("signed_int.id", 2_000_000_000.0 / 2_147_483_647.0),
        ("unsigned_int.id", 2_000_000_000.0 / 4_294_967_295.0),
        (
            "half_big.id",
            4_611_686_018_427_387_904.0 / 9_223_372_036_854_775_807.0,
        ),
        ("exhausted_big.id", 1.0),
        ("untouched.id", 0.0),
        ("merge_part.id", 1_000.0 / 2_147_483_647.0),
        // One value left of 2^63 or 2^64: as close to 1 as a double gets, and not 1.
        ("last_big.id", 1.0),
        ("last_big_unsigned.id", 1.0),
        ("cafe.id", 128.0 / 255.0),
        ("café.id", 100.0 / 9_223_372_036_854_775_807.0),
    ]
    .into_iter()
    .chain(case_pair.into_iter().filter(|_| case_sensitive))
    .map(|(column, ratio)| (column.to_string(), ratio))
    .collect()
}

/// Compares what was published with `expected`: the same columns, the same ratios, and
/// exactly 1 for the columns in `exhausted` and for no other.
fn check_ratios(
    ratios: &BTreeMap<String, f64>,
    expected: &BTreeMap<String, f64>,
    exhausted: &[&str],
) -> Result<()> {
    anyhow::ensure!(
        ratios.keys().eq(expected.keys()),
        "columns published: {:?}, expected: {:?}",
        ratios.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (column, ratio) in ratios {
        let wanted = expected.get(column).context("an expected column")?;
        anyhow::ensure!(
            (ratio - wanted).abs() < 1e-12,
            "{column} reads {ratio}, its counter says {wanted}"
        );
        anyhow::ensure!(
            (*ratio >= 1.0) == exhausted.contains(&column.as_str()),
            "{column} reads {ratio}: 1 is for a column without a value left, and only for that"
        );
    }
    Ok(())
}

/// The collector against a schema whose every counter is known.
#[tokio::test]
async fn test_auto_increment_collector_publishes_the_range_used() -> Result<()> {
    const SCHEMA: &str = "mdbexp_autoinc";
    const USER: &str = "mdbexp_autoinc_reader";

    let admin = common::create_test_pool().await?;
    let checked = async {
        let reader = create_fixture(&admin, SCHEMA, USER).await?;
        let checked = check_range_used(&admin, &reader, SCHEMA).await;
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

/// Twenty BIGINT columns with one value left, whose names sort first. A double ranks them
/// level with the columns that have none left, and those must still be published.
async fn check_exhausted_stay_published(
    admin: &MySqlPool,
    reader: &MySqlPool,
    schema: &str,
    collector: &AutoIncrementCollector,
    registry: &Registry,
    exhausted: &[&str],
) -> Result<()> {
    let mut near = String::new();
    for n in 0..MAX_COLUMNS {
        write!(
            near,
            "CREATE TABLE aa_near_{n:02} (id BIGINT AUTO_INCREMENT PRIMARY KEY) \
             AUTO_INCREMENT=9223372036854775807;"
        )?;
    }
    run_in(admin, schema, &near).await?;
    collector.collect(reader).await?;
    let (ratios, series) = published(registry, schema);
    anyhow::ensure!(series == MAX_COLUMNS, "{series} series published");
    for column in exhausted {
        anyhow::ensure!(
            ratios.get(*column).is_some_and(|ratio| *ratio >= 1.0),
            "{column} has no value left and is not among the {MAX_COLUMNS} published: {:?}",
            ratios.keys().collect::<Vec<_>>()
        );
    }
    anyhow::ensure!(
        ratios.values().filter(|ratio| **ratio >= 1.0).count() == exhausted.len(),
        "only {} columns have no value left: {ratios:?}",
        exhausted.len()
    );
    Ok(())
}

async fn check_range_used(admin: &MySqlPool, reader: &MySqlPool, schema: &str) -> Result<()> {
    let collector = AutoIncrementCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;

    // A schema without tables: nothing to publish, and that is not an error.
    collector.collect(reader).await?;
    anyhow::ensure!(published(&registry, schema).1 == 0);

    // With `lower_case_table_names` set, names that differ only in case are one table.
    let lower_case: u64 = sqlx::query_scalar("SELECT @@lower_case_table_names")
        .fetch_one(admin)
        .await?;
    let case_sensitive = lower_case == 0;
    run_in(admin, schema, TABLES).await?;
    if case_sensitive {
        run_in(admin, schema, CASE_PAIR).await?;
    }
    // A ratio of 1 claims that the next insert fails. It does.
    for column in EXHAUSTED {
        let table = column.trim_end_matches(".id");
        let refused = run_in(admin, schema, &format!("INSERT INTO {table} VALUES ()")).await;
        anyhow::ensure!(
            refused.is_err(),
            "{table} was expected to have no value left"
        );
    }

    collector.collect(reader).await?;
    let (ratios, series) = published(&registry, schema);
    let mut expected = expected_ratios(case_sensitive);
    check_ratios(&ratios, &expected, &EXHAUSTED)?;
    // The account sees one schema, so these are all the series there are.
    anyhow::ensure!(
        series == expected.len(),
        "the account should see the fixture only"
    );

    // A ratio below 1 claims that a value is left. One is, and then none.
    let mut exhausted = EXHAUSTED.to_vec();
    for table in ["last_big", "last_big_unsigned"] {
        run_in(admin, schema, &format!("INSERT INTO {table} VALUES ()"))
            .await
            .with_context(|| format!("{table} was expected to have one value left"))?;
        let refused = run_in(admin, schema, &format!("INSERT INTO {table} VALUES ()")).await;
        anyhow::ensure!(refused.is_err(), "{table} was expected to be exhausted now");
    }
    exhausted.extend(["last_big.id", "last_big_unsigned.id"]);
    collector.collect(reader).await?;
    let (ratios, _) = published(&registry, schema);
    check_ratios(&ratios, &expected, &exhausted)?;

    // More columns than are published: the ones closest to the end stay, the rest of the
    // earlier snapshot goes.
    let mut fillers = String::new();
    for n in 1..=13_u8 {
        write!(
            fillers,
            "CREATE TABLE filler_{n:02} (id TINYINT UNSIGNED AUTO_INCREMENT PRIMARY KEY) \
             AUTO_INCREMENT={};",
            n + 1
        )?;
        expected.insert(format!("filler_{n:02}.id"), f64::from(n) / 255.0);
    }
    run_in(admin, schema, &fillers).await?;
    collector.collect(reader).await?;
    let (ratios, series) = published(&registry, schema);
    anyhow::ensure!(series == MAX_COLUMNS, "{series} series published");
    // No two of the fixture's ratios are equal near the 20th place, so the columns that
    // stay are the 20 highest.
    let mut ranked: Vec<(&String, &f64)> = expected.iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(a.1));
    let kept: std::collections::BTreeSet<&String> = ranked
        .iter()
        .take(MAX_COLUMNS)
        .map(|(column, _)| *column)
        .collect();
    anyhow::ensure!(
        ratios.keys().collect::<std::collections::BTreeSet<_>>() == kept,
        "columns published: {:?}, the {MAX_COLUMNS} closest to their end: {kept:?}",
        ratios.keys().collect::<Vec<_>>()
    );
    anyhow::ensure!(
        !ratios.contains_key("untouched.id") && ratios.contains_key("filler_13.id"),
        "an untouched column outranked one in use: {ratios:?}"
    );

    check_exhausted_stay_published(admin, reader, schema, &collector, &registry, &exhausted)
        .await?;

    // The tables are gone: so are their series.
    run_in(
        admin,
        schema,
        &format!("DROP DATABASE `{schema}`; CREATE DATABASE `{schema}`;"),
    )
    .await?;
    collector.collect(reader).await?;
    let (_, series) = published(&registry, schema);
    anyhow::ensure!(
        series == 0,
        "{series} series left after the tables were dropped"
    );
    Ok(())
}

/// A query error is a fault: it is reported, and the last snapshot stays.
#[tokio::test]
async fn test_auto_increment_collector_keeps_its_snapshot_on_a_query_error() -> Result<()> {
    let pool = common::create_test_pool().await?;
    let collector = AutoIncrementCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector
        .used_ratio()
        .with_label_values(&["mdbexp_ghost", "orders", "id"])
        .set(0.75);

    pool.close().await;
    assert!(
        collector.collect(&pool).await.is_err(),
        "a closed pool must be reported as an error"
    );
    let (ratios, _) = published(&registry, "mdbexp_ghost");
    assert_eq!(ratios.get("orders.id"), Some(&0.75));
    Ok(())
}
