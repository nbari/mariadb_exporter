//! What the `index_usage` collector reports from each of its two sources, and from neither.
//!
//! The sources are global server settings (`userstat`, the Performance Schema and what it
//! is set up to watch), so each test starts a disposable server of its own and never
//! touches the shared test server.

mod common;

use anyhow::{Context as _, Result};
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::index_usage::{IndexUsageCollector, MAX_INDEXES};
use prometheus::Registry;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const SCHEMA: &str = "mdbexp_idx";

const ROWS_READ: &str = "mariadb_index_usage_rows_read_total";
const UNUSED_INDEXES: &str = "mariadb_index_usage_unused_indexes";
const UNUSED_INDEX_SIZE: &str = "mariadb_index_usage_unused_index_size_bytes";
const SOURCE_INFO: &str = "mariadb_index_usage_source_info";

const FAMILIES: [&str; 4] = [ROWS_READ, UNUSED_INDEXES, UNUSED_INDEX_SIZE, SOURCE_INFO];

/// Tables with one row, a primary key that the workload reads once and an index that
/// nothing reads: more of each than a list holds.
const FILLERS: usize = 22;

/// The indexes of the fixture that count as unused: not unique, `BTREE`, never read by
/// [`run_workload`]. `(table, index)`.
///
/// Not among them, although nothing reads them either: `orders.uq_ref` (unique),
/// `docs.ft_body` (full-text), the primary keys, and `Mixed.by_k`, which the workload does
/// read and which differs from the unused `mixed.by_k` only in the case of its table.
const UNUSED: [(&str, &str); 13] = [
    ("orders", "never_read"),
    ("mixed", "by_k"),
    ("parted", "by_v"),
    // `#P#` is how InnoDB names a partition, and also part of these tables' own names.
    ("tag", "by_k"),
    ("tag#P#x", "by_k"),
    ("par#P#ted", "by_v"),
    ("bare", "by_k"),
    ("bare#P#x", "by_k"),
    ("sub", "by_a"),
    // A table, and another one called what the first one's partition is recorded as.
    ("part", "by_k"),
    ("part#P#p0", "by_k"),
    ("my", "by_j"),
    // Backs a foreign key and nothing else. Documented: the checks of the constraint are
    // not counted as reads, by either source.
    ("child", "fk_parent"),
];

async fn create_fixture(pool: &MySqlPool) -> Result<()> {
    let lower_case: u64 = sqlx::query_scalar("SELECT @@lower_case_table_names")
        .fetch_one(pool)
        .await?;
    anyhow::ensure!(
        lower_case == 0,
        "the fixture needs table names that differ in case only"
    );

    let mut statements = format!(
        "CREATE DATABASE `{SCHEMA}`; USE `{SCHEMA}`;
         CREATE TABLE orders (
             id INT PRIMARY KEY, customer INT NOT NULL, ref INT NOT NULL,
             note VARCHAR(200) NOT NULL,
             KEY by_customer (customer), KEY never_read (note), UNIQUE KEY uq_ref (ref)
         ) ENGINE=InnoDB;
         INSERT INTO orders
             SELECT seq, seq MOD 20, seq, CONCAT(REPEAT('n', 100), seq) FROM seq_1_to_2000;
         CREATE TABLE Mixed (id INT PRIMARY KEY, k INT, KEY by_k (k)) ENGINE=InnoDB;
         INSERT INTO Mixed VALUES (1, 1), (2, 1), (3, 1), (4, 2);
         CREATE TABLE mixed (id INT PRIMARY KEY, k INT, KEY by_k (k)) ENGINE=InnoDB;
         INSERT INTO mixed SELECT seq, seq FROM seq_1_to_3000;
         CREATE TABLE parted (
             id INT PRIMARY KEY, k INT, v INT, KEY by_k (k), KEY by_v (v)
         ) ENGINE=InnoDB PARTITION BY HASH (id) PARTITIONS 3;
         INSERT INTO parted SELECT seq, seq MOD 4, seq FROM seq_1_to_40;
         CREATE TABLE my (id INT PRIMARY KEY, j INT, KEY by_j (j)) ENGINE=MyISAM;
         INSERT INTO my VALUES (1, 1);
         CREATE TABLE docs (
             id INT PRIMARY KEY, body TEXT, FULLTEXT KEY ft_body (body)
         ) ENGINE=InnoDB;
         INSERT INTO docs VALUES (1, 'an index that is searched but never read');
         CREATE TABLE parent (id INT PRIMARY KEY) ENGINE=InnoDB;
         CREATE TABLE child (
             id INT PRIMARY KEY, parent_id INT, KEY fk_parent (parent_id),
             FOREIGN KEY (parent_id) REFERENCES parent (id)
         ) ENGINE=InnoDB;
         INSERT INTO parent VALUES (1), (2);
         INSERT INTO child VALUES (1, 1);
         CREATE TABLE tag (id INT PRIMARY KEY, k INT, KEY by_k (k)) ENGINE=InnoDB;
         INSERT INTO tag SELECT seq, seq FROM seq_1_to_1500;
         CREATE TABLE `tag#P#x` (id INT PRIMARY KEY, k INT, KEY by_k (k)) ENGINE=InnoDB;
         INSERT INTO `tag#P#x` SELECT seq, seq FROM seq_1_to_6000;
         CREATE TABLE `par#P#ted` (id INT PRIMARY KEY, v INT, KEY by_v (v))
             ENGINE=InnoDB PARTITION BY HASH (id) PARTITIONS 2;
         INSERT INTO `par#P#ted` VALUES (1, 1), (2, 2);
         CREATE TABLE bare (id INT PRIMARY KEY, k INT, KEY by_k (k))
             ENGINE=InnoDB STATS_PERSISTENT=0;
         INSERT INTO bare VALUES (1, 1);
         CREATE TABLE `bare#P#x` (id INT PRIMARY KEY, k INT, KEY by_k (k)) ENGINE=InnoDB;
         INSERT INTO `bare#P#x` SELECT seq, seq FROM seq_1_to_3000;
         CREATE TABLE sub (id INT, d INT, a INT, PRIMARY KEY (id, d), KEY by_a (a))
             ENGINE=InnoDB PARTITION BY RANGE (d) SUBPARTITION BY HASH (id) SUBPARTITIONS 2
             (PARTITION Old VALUES LESS THAN (10),
              PARTITION `New#P#er` VALUES LESS THAN MAXVALUE);
         INSERT INTO sub VALUES (1, 1, 1), (2, 20, 2);
         CREATE TABLE part (id INT PRIMARY KEY, k INT, KEY by_k (k))
             ENGINE=InnoDB PARTITION BY HASH (id) PARTITIONS 2;
         INSERT INTO part SELECT seq, seq FROM seq_1_to_4000;
         CREATE TABLE `part#P#p0` (id INT PRIMARY KEY, k INT, KEY by_k (k))
             ENGINE=InnoDB STATS_PERSISTENT=0;
         INSERT INTO `part#P#p0` VALUES (1, 1);"
    );
    let mut sized = String::from(
        "ANALYZE TABLE orders, Mixed, mixed, parted, docs, parent, child, tag, `tag#P#x`, \
         `par#P#ted`, bare, `bare#P#x`, sub, part, `part#P#p0`",
    );
    for filler in 1..=FILLERS {
        write!(
            statements,
            "CREATE TABLE filler_{filler:02} (id INT PRIMARY KEY, k INT, KEY by_k (k)) ENGINE=InnoDB;
             INSERT INTO filler_{filler:02} VALUES (1, 1);"
        )?;
        write!(sized, ", filler_{filler:02}")?;
    }
    // The sizes are InnoDB's persistent statistics: as of the last ANALYZE.
    write!(statements, "{sized};")?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(statements))
        .execute(pool)
        .await?;
    Ok(())
}

/// Reads through some indexes and not through others. Run once per source that counts.
async fn run_workload(pool: &MySqlPool) -> Result<()> {
    let mut statements = format!(
        "SELECT COUNT(*) FROM `{SCHEMA}`.orders FORCE INDEX (by_customer) WHERE customer = 7;
         SELECT id FROM `{SCHEMA}`.Mixed FORCE INDEX (by_k) WHERE k = 1;
         SELECT id FROM `{SCHEMA}`.parted FORCE INDEX (by_k) WHERE k = 1;
         SELECT COUNT(*) FROM `{SCHEMA}`.docs WHERE MATCH (body) AGAINST ('searched');
         DELETE FROM `{SCHEMA}`.parent WHERE id = 2;"
    );
    for filler in 1..=FILLERS {
        write!(
            statements,
            "SELECT k FROM `{SCHEMA}`.filler_{filler:02} WHERE id = 1;"
        )?;
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(statements))
        .execute(pool)
        .await?;
    Ok(())
}

/// The series of one family that belong to the fixture's schema, by `(table, index)`.
fn by_index(registry: &Registry, family: &str) -> BTreeMap<(String, String), f64> {
    let label = |metric: &prometheus::proto::Metric, name: &str| {
        metric
            .get_label()
            .iter()
            .find(|label| label.name() == name)
            .map_or_else(String::new, |label| label.value().to_string())
    };
    registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .flat_map(|f| f.get_metric().iter())
        .filter(|metric| label(metric, "schema") == SCHEMA)
        .map(|metric| {
            (
                (label(metric, "table"), label(metric, "index")),
                metric.get_gauge().value(),
            )
        })
        .collect()
}

/// How many series the collector publishes in all.
fn published(registry: &Registry) -> usize {
    registry
        .gather()
        .iter()
        .filter(|f| FAMILIES.contains(&f.name()))
        .map(|f| f.get_metric().len())
        .sum()
}

/// The one value of a family without labels, or of `source_info` for `source`.
fn single(registry: &Registry, family: &str, source: Option<&str>) -> Option<f64> {
    registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .flat_map(|f| f.get_metric().iter())
        .find(|metric| match source {
            Some(source) => metric
                .get_label()
                .iter()
                .any(|label| label.name() == "source" && label.value() == source),
            None => metric.get_label().is_empty(),
        })
        .map(|metric| metric.get_gauge().value())
}

fn key(table: &str, index: &str) -> (String, String) {
    (table.to_string(), index.to_string())
}

/// A collector with series that an earlier scrape would have left.
fn seeded_collector() -> Result<(IndexUsageCollector, Registry)> {
    let collector = IndexUsageCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector
        .rows_read()
        .with_label_values(&["gone", "gone", "gone"])
        .set(1);
    collector
        .unused_indexes()
        .with_label_values::<&str>(&[])
        .set(9);
    Ok((collector, registry))
}

/// What the collector must say about the fixture after one [`run_workload`] counted by
/// `source`. The server holds nothing but the fixture, so the figures are exact.
async fn check_fixture(pool: &MySqlPool, source: &str) -> Result<()> {
    let (collector, registry) = seeded_collector()?;
    collector.collect(pool).await?;

    anyhow::ensure!(
        single(&registry, SOURCE_INFO, Some(source)) == Some(1.0),
        "the source is not {source}"
    );

    // The most-read: 100 of the 2000 orders belong to customer 7; three rows of `Mixed`
    // have k = 1, ten of `parted`; one row by primary key in each filler table.
    let read = by_index(&registry, ROWS_READ);
    anyhow::ensure!(
        read.len() == MAX_INDEXES,
        "{source}: {} indexes are listed as read: {read:?}",
        read.len()
    );
    for (table, index, rows) in [
        ("orders", "by_customer", 100.0),
        ("parted", "by_k", 10.0),
        ("Mixed", "by_k", 3.0),
        ("filler_01", "PRIMARY", 1.0),
    ] {
        let reported = read.get(&key(table, index)).copied();
        anyhow::ensure!(
            reported.is_some_and(|reported| (reported - rows).abs() < f64::EPSILON),
            "{source}: {table}.{index} reads {reported:?}, the workload read {rows} rows"
        );
    }
    anyhow::ensure!(
        !read.contains_key(&key("mixed", "by_k")),
        "{source}: mixed.by_k was given the reads of Mixed.by_k"
    );

    // Unused: the named ones and the index of every filler table.
    let expected = f64::from(u32::try_from(UNUSED.len() + FILLERS)?);
    let unused = single(&registry, UNUSED_INDEXES, None);
    anyhow::ensure!(
        unused == Some(expected),
        "{source}: {unused:?} indexes are unused, the fixture has {expected}"
    );

    let sizes = by_index(&registry, UNUSED_INDEX_SIZE);
    anyhow::ensure!(
        sizes.len() == MAX_INDEXES,
        "{source}: {} unused indexes are listed: {sizes:?}",
        sizes.len()
    );
    check_sizes(pool, source, &sizes).await
}

/// The list of the largest unused indexes: who is on it, who is not, and their sizes.
async fn check_sizes(
    pool: &MySqlPool,
    source: &str,
    sizes: &BTreeMap<(String, String), f64>,
) -> Result<()> {
    let page: f64 = sqlx::query_scalar("SELECT CAST(@@innodb_page_size AS DOUBLE)")
        .fetch_one(pool)
        .await?;
    // What InnoDB says of an index of a table that is not partitioned, read the plain way.
    let recorded = async |table: &str, index: &str| -> Result<f64> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(stat_value * @@innodb_page_size AS DOUBLE)
             FROM mysql.innodb_index_stats
             WHERE database_name = '{SCHEMA}' AND table_name = '{table}'
               AND index_name = '{index}' AND stat_name = 'size'"
        )))
        .fetch_one(pool)
        .await?)
    };
    let never_read = recorded("orders", "never_read").await?;
    anyhow::ensure!(never_read > 10.0 * page, "never_read is {never_read} bytes");
    // Two tables, not a table and its partition `x`: each has its own size.
    let tag = recorded("tag", "by_k").await?;
    let tag_x = recorded("tag#P#x", "by_k").await?;
    anyhow::ensure!(
        page < tag && tag < tag_x,
        "tag.by_k is {tag} bytes and `tag#P#x`.by_k {tag_x}"
    );
    let bare_x = recorded("bare#P#x", "by_k").await?;
    anyhow::ensure!(bare_x > page, "`bare#P#x`.by_k is {bare_x} bytes");
    // The only row under that name is the one of the partition `p0` of `part`.
    let part = recorded("part#P#p0", "by_k").await? + recorded("part#P#p1", "by_k").await?;
    anyhow::ensure!(part > 2.0 * page, "part.by_k is {part} bytes");

    for (table, index, bytes, why) in [
        ("orders", "never_read", never_read, "the largest"),
        // One page in each of three partitions.
        ("parted", "by_v", 3.0 * page, "summed over its partitions"),
        ("tag", "by_k", tag, "its own, without that of `tag#P#x`"),
        (
            "tag#P#x",
            "by_k",
            tag_x,
            "a table of that name, not a partition",
        ),
        (
            "par#P#ted",
            "by_v",
            2.0 * page,
            "two partitions of a table with #P# in its name",
        ),
        ("bare#P#x", "by_k", bare_x, "its own"),
        ("part", "by_k", part, "the sum of its two partitions"),
        (
            "sub",
            "by_a",
            4.0 * page,
            "two subpartitions in each of two partitions, one with #P# in its name",
        ),
        (
            "child",
            "fk_parent",
            page,
            "a page, first by name among those",
        ),
    ] {
        let reported = sizes.get(&key(table, index)).copied();
        anyhow::ensure!(
            reported.is_some_and(|reported| (reported - bytes).abs() < f64::EPSILON),
            "{source}: {table}.{index} is {reported:?} bytes, expected {bytes} ({why})"
        );
    }
    let mixed = sizes.get(&key("mixed", "by_k")).copied();
    anyhow::ensure!(
        mixed.is_some_and(|bytes| bytes > page),
        "{source}: mixed.by_k, unused and larger than a page, is {mixed:?}"
    );
    for (table, index, why) in [
        ("Mixed", "by_k", "it is read"),
        ("orders", "by_customer", "it is read"),
        ("orders", "uq_ref", "it is unique"),
        ("orders", "PRIMARY", "it is the primary key"),
        (
            "docs",
            "ft_body",
            "a full-text search is not counted as a read",
        ),
        ("my", "by_j", "MyISAM has no size on record"),
        (
            "bare",
            "by_k",
            "its table has no size on record, and `bare#P#x` is another table",
        ),
        (
            "part#P#p0",
            "by_k",
            "the size on record under that name is that of a partition of `part`",
        ),
        ("filler_22", "by_k", "20 larger or earlier ones come first"),
    ] {
        anyhow::ensure!(
            !sizes.contains_key(&key(table, index)),
            "{source}: {table}.{index} is listed as unused, but {why}"
        );
    }
    Ok(())
}

/// The collector publishes nothing, and takes back what an earlier scrape left.
async fn check_nothing(pool: &MySqlPool, why: &str) -> Result<()> {
    let (collector, registry) = seeded_collector()?;
    collector.collect(pool).await?;
    let left = published(&registry);
    anyhow::ensure!(left == 0, "{why}: {left} series are published");
    Ok(())
}

async fn execute(pool: &MySqlPool, statement: &str) -> Result<()> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(statement.to_string()))
        .execute(pool)
        .await
        .with_context(|| statement.to_string())?;
    Ok(())
}

async fn performance_schema_then_userstat(pool: &MySqlPool) -> Result<()> {
    create_fixture(pool).await?;
    // Creating and analyzing the fixture is not part of what is measured.
    execute(
        pool,
        "TRUNCATE TABLE performance_schema.table_io_waits_summary_by_index_usage",
    )
    .await?;
    run_workload(pool).await?;
    check_fixture(pool, "performance_schema").await?;

    // Told to leave tables out, the Performance Schema has no reads on record for them,
    // and each of their indexes would be reported as unused.
    execute(
        pool,
        "UPDATE performance_schema.setup_objects SET ENABLED = 'NO'
         WHERE OBJECT_TYPE = 'TABLE' AND OBJECT_SCHEMA = '%'",
    )
    .await?;
    check_nothing(pool, "no table is watched").await?;
    execute(
        pool,
        "UPDATE performance_schema.setup_objects SET ENABLED = 'YES'
         WHERE OBJECT_TYPE = 'TABLE' AND OBJECT_SCHEMA = '%'",
    )
    .await?;
    execute(
        pool,
        "INSERT INTO performance_schema.setup_objects
             (OBJECT_TYPE, OBJECT_SCHEMA, OBJECT_NAME, ENABLED, TIMED)
         VALUES ('TABLE', 'mdbexp_idx', '%', 'NO', 'NO')",
    )
    .await?;
    check_nothing(pool, "one schema is not watched").await?;
    execute(
        pool,
        "DELETE FROM performance_schema.setup_objects
         WHERE OBJECT_TYPE = 'TABLE' AND OBJECT_SCHEMA = 'mdbexp_idx'",
    )
    .await?;
    uninstrumented_threads(pool).await?;

    // `userstat` wins once it is on. It counts from now: the same workload again.
    execute(pool, "SET GLOBAL userstat = 1").await?;
    run_workload_again(pool).await?;
    check_fixture(pool, "userstat").await
}

/// While the `thread_instrumentation` consumer is on, the Performance Schema counts the
/// reads of instrumented threads only. A session that is not instrumented reads through
/// an index, and the index stays at no reads.
async fn uninstrumented_threads(pool: &MySqlPool) -> Result<()> {
    // New sessions of every account.
    execute(
        pool,
        "UPDATE performance_schema.setup_actors SET ENABLED = 'NO'",
    )
    .await?;
    check_nothing(pool, "no account is instrumented").await?;
    // With the consumer off the threads are not asked, and every read is counted.
    execute(
        pool,
        "UPDATE performance_schema.setup_consumers SET ENABLED = 'NO'
         WHERE NAME = 'thread_instrumentation'",
    )
    .await?;
    let (collector, registry) = seeded_collector()?;
    collector.collect(pool).await?;
    anyhow::ensure!(
        single(&registry, SOURCE_INFO, Some("performance_schema")) == Some(1.0),
        "without thread instrumentation every read is counted, whatever the accounts"
    );
    execute(
        pool,
        "UPDATE performance_schema.setup_consumers SET ENABLED = 'YES'
         WHERE NAME = 'thread_instrumentation'",
    )
    .await?;
    execute(
        pool,
        "UPDATE performance_schema.setup_actors SET ENABLED = 'YES'",
    )
    .await?;

    // One session that is there now.
    let mut session = pool.acquire().await?;
    sqlx::raw_sql(
        "UPDATE performance_schema.threads SET INSTRUMENTED = 'NO'
         WHERE PROCESSLIST_ID = CONNECTION_ID()",
    )
    .execute(&mut *session)
    .await?;
    let checked = check_nothing(pool, "a session is not instrumented").await;
    // Every session, not only this one: the pool may have opened another while no account
    // was instrumented, and that one stays without.
    sqlx::raw_sql(
        "UPDATE performance_schema.threads SET INSTRUMENTED = 'YES'
         WHERE INSTRUMENTED <> 'YES'",
    )
    .execute(&mut *session)
    .await?;
    drop(session);
    checked?;

    let (collector, registry) = seeded_collector()?;
    collector.collect(pool).await?;
    anyhow::ensure!(
        single(&registry, SOURCE_INFO, Some("performance_schema")) == Some(1.0),
        "with every account and thread instrumented again the source is back"
    );
    Ok(())
}

/// [`run_workload`], with the row its `DELETE` removed put back first.
async fn run_workload_again(pool: &MySqlPool) -> Result<()> {
    execute(pool, &format!("INSERT INTO `{SCHEMA}`.parent VALUES (2)")).await?;
    run_workload(pool).await
}

#[tokio::test]
async fn reads_and_unused_indexes_come_from_the_performance_schema_or_from_userstat() -> Result<()>
{
    let Some((_container, pool)) = common::containers::isolated_mariadb(
        "reads_and_unused_indexes_come_from_the_performance_schema_or_from_userstat",
        &["--performance-schema=ON"],
    )
    .await?
    else {
        return Ok(());
    };
    let checked = performance_schema_then_userstat(&pool).await;
    pool.close().await;
    checked
}

/// An account that may read one schema is told about the indexes of that schema, and of
/// no other: `information_schema.STATISTICS` lists nothing else, whatever the statistics
/// tables hold.
async fn a_narrower_account_sees_its_schemas_only(
    server: &common::containers::MariaDb,
    admin: &MySqlPool,
) -> Result<()> {
    const OTHER: &str = "mdbexp_idx_other";
    const READER: &str = "mdbexp_idx_reader";
    execute(
        admin,
        &format!(
            "CREATE DATABASE `{OTHER}`;
             CREATE TABLE `{OTHER}`.lonely (id INT PRIMARY KEY, v INT, KEY by_v (v)) ENGINE=InnoDB;
             INSERT INTO `{OTHER}`.lonely VALUES (1, 1);
             SELECT v FROM `{OTHER}`.lonely WHERE id = 1;
             CREATE USER '{READER}'@'%' IDENTIFIED BY 'reader';
             GRANT SELECT ON `mdbexp\\_idx\\_other`.* TO '{READER}'@'%';
             GRANT SELECT ON mysql.innodb_index_stats TO '{READER}'@'%';"
        ),
    )
    .await?;
    let reader = MySqlPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect_with(
            MySqlConnectOptions::new()
                .host(&server.host)
                .port(server.port)
                .username(READER)
                .password("reader")
                .database(OTHER),
        )
        .await?;

    let (collector, registry) = seeded_collector()?;
    let collected = collector.collect(&reader).await;
    reader.close().await;
    collected?;

    let unused = single(&registry, UNUSED_INDEXES, None);
    anyhow::ensure!(
        unused == Some(1.0),
        "the reader sees one unused index, {unused:?} are counted"
    );
    for family in [ROWS_READ, UNUSED_INDEX_SIZE] {
        let schemas: Vec<String> = registry
            .gather()
            .iter()
            .filter(|f| f.name() == family)
            .flat_map(|f| f.get_metric().iter())
            .flat_map(|metric| metric.get_label().iter())
            .filter(|label| label.name() == "schema")
            .map(|label| label.value().to_string())
            .collect();
        anyhow::ensure!(
            schemas == [OTHER],
            "{family} names the schemas {schemas:?} to an account that reads {OTHER} only"
        );
    }
    execute(
        admin,
        &format!("DROP USER '{READER}'@'%'; DROP DATABASE `{OTHER}`"),
    )
    .await
}

async fn no_source_then_userstat_then_none(
    server: &common::containers::MariaDb,
    pool: &MySqlPool,
) -> Result<()> {
    create_fixture(pool).await?;
    run_workload(pool).await?;
    // Neither source counts: "no reads on record" would be true of every index.
    check_nothing(pool, "userstat and the Performance Schema are off").await?;

    execute(pool, "SET GLOBAL userstat = 1").await?;
    run_workload_again(pool).await?;
    check_fixture(pool, "userstat").await?;
    a_narrower_account_sees_its_schemas_only(server, pool).await?;

    // Switched off, the table keeps what it counted and counts no more. It is no longer
    // a statement about which indexes are read.
    execute(pool, "SET GLOBAL userstat = 0").await?;
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.INDEX_STATISTICS")
        .fetch_one(pool)
        .await?;
    anyhow::ensure!(
        kept > 0,
        "the statistics were expected to outlive the setting"
    );
    check_nothing(pool, "userstat was switched off").await
}

#[tokio::test]
async fn without_a_source_that_counts_nothing_is_published() -> Result<()> {
    let Some((server, pool)) = common::containers::isolated_mariadb(
        "without_a_source_that_counts_nothing_is_published",
        &[],
    )
    .await?
    else {
        return Ok(());
    };
    let checked = no_source_then_userstat_then_none(&server, &pool).await;
    pool.close().await;
    checked
}

/// Measured with `performance_schema_max_table_instances = 2`: the summary table has no
/// row for the fixture's tables, and `Performance_schema_table_instances_lost` is above 0.
/// Read as it is, every index of the fixture would be reported as unused.
#[tokio::test]
async fn a_performance_schema_that_lost_tables_is_not_a_source() -> Result<()> {
    let Some((_container, pool)) = common::containers::isolated_mariadb(
        "a_performance_schema_that_lost_tables_is_not_a_source",
        &[
            "--performance-schema=ON",
            "--performance-schema-max-table-instances=2",
        ],
    )
    .await?
    else {
        return Ok(());
    };
    let checked = async {
        create_fixture(&pool).await?;
        run_workload(&pool).await?;
        let lost: i64 = sqlx::query_scalar(
            "SELECT CAST(VARIABLE_VALUE AS SIGNED) FROM information_schema.GLOBAL_STATUS
             WHERE VARIABLE_NAME = 'PERFORMANCE_SCHEMA_TABLE_INSTANCES_LOST'",
        )
        .fetch_one(&pool)
        .await?;
        anyhow::ensure!(lost > 0, "the server was expected to lose tables");
        check_nothing(&pool, "the Performance Schema lost tables").await
    }
    .await;
    pool.close().await;
    checked
}
