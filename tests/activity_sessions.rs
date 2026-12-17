//! What the `activity` collector says about sessions in a known state.
//!
//! One account holds a session in each state an incident is made of: idle, idle inside a
//! transaction that wrote, idle inside one that read, a statement behind a metadata lock,
//! a statement behind a row lock, and a statement that just takes long. The collector
//! reads through the exporter's own pool, under an account of its own.
//!
//! This is a test binary of its own because it counts sessions: the tests of a binary run
//! at the same time, and each opens and closes sessions of its own.
//!
//! The second test is about time: it asks a server of its own, in a time zone with
//! daylight saving, how old a transaction is across a change of the clocks. It opens no
//! session on the shared server.

mod common;

use anyhow::{Context as _, Result};
use mariadb_exporter::collectors::Collector;
use mariadb_exporter::collectors::activity::{ActivityCollector, transaction_age_sql};
use prometheus::Registry;
use secrecy::SecretString;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlPoolOptions};
use sqlx::{ConnectOptions as _, MySqlPool};
use std::str::FromStr as _;
use std::time::Duration;

const SCHEMA: &str = "mdbexp_activity";
/// The account whose sessions are observed.
const APP: &str = "mdbexp_activity_app";
/// The account the collector reads with: `PROCESS` and nothing else.
const EXPORTER: &str = "mdbexp_activity_exp";

const SESSIONS: &str = "mariadb_info_schema_processlist_sessions";
const SESSIONS_BY_USER: &str = "mariadb_info_schema_processlist_sessions_by_user";
const LONGEST_STATEMENT: &str = "mariadb_info_schema_processlist_longest_statement_seconds";
const TRANSACTIONS: &str = "mariadb_info_schema_innodb_trx_transactions";
const OLDEST_TRANSACTION: &str = "mariadb_info_schema_innodb_trx_oldest_transaction_seconds";
const TRANSACTIONS_OLDER_THAN: &str = "mariadb_info_schema_innodb_trx_transactions_older_than";
const IDLE_IN_TRANSACTION: &str = "mariadb_info_schema_innodb_trx_idle_sessions";

/// The value of the series of `family` that has exactly these labels, if there is one.
fn value(registry: &Registry, family: &str, labels: &[(&str, &str)]) -> Option<f64> {
    registry
        .gather()
        .iter()
        .filter(|f| f.name() == family)
        .flat_map(|f| f.get_metric().iter())
        .find(|metric| {
            metric.get_label().len() == labels.len()
                && labels.iter().all(|(name, value)| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.name() == *name && label.value() == *value)
                })
        })
        .map(|metric| metric.get_gauge().value())
}

/// [`value`], or an error that names the missing series.
fn published(registry: &Registry, family: &str, labels: &[(&str, &str)]) -> Result<f64> {
    value(registry, family, labels).with_context(|| format!("no series {family}{labels:?}"))
}

async fn create_fixture(admin: &MySqlPool) -> Result<()> {
    // `_` and `%` are wildcards in the database name of a grant.
    let only_this_schema = SCHEMA.replace('_', "\\_").replace('%', "\\%");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS `{SCHEMA}`;
         DROP USER IF EXISTS '{APP}'@'%';
         DROP USER IF EXISTS '{EXPORTER}'@'%';
         CREATE DATABASE `{SCHEMA}`;
         CREATE TABLE `{SCHEMA}`.orders (id INT PRIMARY KEY, v INT) ENGINE=InnoDB;
         INSERT INTO `{SCHEMA}`.orders VALUES (1, 1), (2, 2);
         CREATE TABLE `{SCHEMA}`.ddl_target (id INT PRIMARY KEY) ENGINE=InnoDB;
         CREATE USER '{APP}'@'%' IDENTIFIED BY 'app';
         GRANT ALL ON `{only_this_schema}`.* TO '{APP}'@'%';
         CREATE USER '{EXPORTER}'@'%' IDENTIFIED BY 'exp';
         GRANT PROCESS ON *.* TO '{EXPORTER}'@'%';"
    )))
    .execute(admin)
    .await?;
    Ok(())
}

/// Ends the observed account's sessions, then drops what [`create_fixture`] made. Every
/// step runs whether or not the one before it worked.
async fn drop_fixture(admin: &MySqlPool) -> Result<()> {
    let sessions: Vec<i64> =
        sqlx::query_scalar("SELECT ID FROM information_schema.PROCESSLIST WHERE USER = ?")
            .bind(APP)
            .fetch_all(admin)
            .await
            .unwrap_or_default();
    for session in sessions {
        // The id is a number the server gave out. A session that is gone already is fine.
        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("KILL {session}")))
            .execute(admin)
            .await;
    }
    let mut failed = None;
    for statement in [
        format!("DROP DATABASE IF EXISTS `{SCHEMA}`"),
        format!("DROP USER IF EXISTS '{APP}'@'%'"),
        format!("DROP USER IF EXISTS '{EXPORTER}'@'%'"),
    ] {
        if let Err(error) = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(admin)
            .await
        {
            failed.get_or_insert(error);
        }
    }
    failed.map_or(Ok(()), |error| Err(error.into()))
}

/// A session of the observed account, outside any pool.
async fn app_session() -> Result<MySqlConnection> {
    Ok(MySqlConnectOptions::from_str(&common::get_test_dsn())?
        .username(APP)
        .password("app")
        .database(SCHEMA)
        .connect()
        .await?)
}

/// The connect options of the account the collector reads with.
fn exporter_options() -> Result<MySqlConnectOptions> {
    Ok(MySqlConnectOptions::from_str(&common::get_test_dsn())?
        .username(EXPORTER)
        .password("exp")
        .database("information_schema"))
}

/// The exporter's pool for the collector's account, with its three sessions open.
async fn exporter_pool() -> Result<MySqlPool> {
    let mut url = url::Url::parse(&common::get_test_dsn())?;
    url.set_username(EXPORTER)
        .map_err(|()| anyhow::anyhow!("cannot set user"))?;
    url.set_password(Some("exp"))
        .map_err(|()| anyhow::anyhow!("cannot set password"))?;
    // The account may not use the DSN's default database.
    url.set_path("");
    let pool = mariadb_exporter::exporter::connect_pool(
        &SecretString::from(url.to_string()),
        Duration::from_secs(15),
    )?;
    // Three statements at once take the pool's three sessions.
    let mut sessions = futures::future::try_join_all((0..3).map(|_| {
        sqlx::query_scalar::<_, u64>("SELECT CAST(CONNECTION_ID() + 0 * SLEEP(0.3) AS UNSIGNED)")
            .fetch_one(&pool)
    }))
    .await?;
    sessions.sort_unstable();
    sessions.dedup();
    anyhow::ensure!(sessions.len() == 3, "the pool opened {sessions:?}");
    Ok(pool)
}

/// Polls `question`, a statement that returns one count for the account bound to it,
/// until it answers `expected`.
async fn eventually(
    admin: &MySqlPool,
    what: &str,
    question: &str,
    user: &str,
    expected: i64,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let seen: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(question.to_string()))
            .bind(user)
            .fetch_one(admin)
            .await?;
        if seen == expected {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{what}: {seen} seen, {expected} expected"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// One count the server gives for the question asked, to compare the collector with.
async fn server_count(admin: &MySqlPool, question: &str) -> Result<f64> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(question.to_string()))
        .fetch_one(admin)
        .await?;
    #[allow(clippy::cast_precision_loss)]
    Ok(count as f64)
}

/// Puts the observed account's six sessions into their states and waits until the server
/// shows them there. Returns the sessions that must stay open.
async fn open_sessions(admin: &MySqlPool) -> Result<Vec<MySqlConnection>> {
    let idle = app_session().await?;

    let mut writer = app_session().await?;
    sqlx::raw_sql("BEGIN; UPDATE orders SET v = v + 1 WHERE id = 1")
        .execute(&mut writer)
        .await?;

    // Reading a table inside a transaction keeps a metadata lock on it.
    let mut reader = app_session().await?;
    sqlx::raw_sql("BEGIN; SELECT * FROM ddl_target")
        .execute(&mut reader)
        .await?;

    // The three statements below end when `drop_fixture` ends their sessions; nobody
    // waits for their answers.
    let mut behind_metadata_lock = app_session().await?;
    tokio::spawn(async move {
        let _ = sqlx::raw_sql("ALTER TABLE ddl_target ADD COLUMN c INT")
            .execute(&mut behind_metadata_lock)
            .await;
    });
    // A prepared statement, as an application's driver sends it: command `Execute`.
    let mut behind_row_lock = app_session().await?;
    tokio::spawn(async move {
        let _ = sqlx::query("UPDATE orders SET v = ? WHERE id = 1")
            .bind(0)
            .execute(&mut behind_row_lock)
            .await;
    });
    let mut slow = app_session().await?;
    tokio::spawn(async move {
        let _ = sqlx::raw_sql("SELECT SLEEP(120)").execute(&mut slow).await;
    });

    eventually(
        admin,
        "sessions behind a metadata lock",
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST
         WHERE USER = ? AND STATE = 'Waiting for table metadata lock'",
        APP,
        1,
    )
    .await?;
    eventually(
        admin,
        "sessions in SLEEP()",
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST
         WHERE USER = ? AND STATE = 'User sleep'",
        APP,
        1,
    )
    .await?;
    eventually(
        admin,
        "transactions behind a row lock",
        "SELECT COUNT(*) FROM information_schema.INNODB_TRX t
         JOIN information_schema.PROCESSLIST p ON p.ID = t.trx_mysql_thread_id
         WHERE p.USER = ? AND t.trx_state = 'LOCK WAIT'",
        APP,
        1,
    )
    .await?;
    Ok(vec![idle, writer, reader])
}

/// The collector's view of the sessions of [`open_sessions`], read through the exporter's
/// pool. Returns the age of the oldest transaction it reported.
async fn check_sessions(admin: &MySqlPool, pool: &MySqlPool) -> Result<f64> {
    // The collector's own account has three sessions, and none of them may be counted.
    eventually(
        admin,
        "sessions of the exporter's pool",
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE USER = ?",
        EXPORTER,
        3,
    )
    .await?;

    let collector = ActivityCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    collector.collect(pool).await?;

    // By account: exact, nobody else uses these two accounts.
    let of_app = published(&registry, SESSIONS_BY_USER, &[("user", APP)])?;
    anyhow::ensure!(
        (of_app - 6.0).abs() < f64::EPSILON,
        "{APP} has {of_app} sessions"
    );
    let of_exporter = value(&registry, SESSIONS_BY_USER, &[("user", EXPORTER)]);
    anyhow::ensure!(
        of_exporter.is_none(),
        "the exporter counted {of_exporter:?} of its own sessions"
    );

    // By command and state: at least the sessions opened here; other clients of the test
    // server may add to them.
    for (command, state, at_least) in [
        ("Sleep", "none", 3.0),
        ("Query", "waiting_for_metadata_lock", 1.0),
        ("Query", "user_sleep", 1.0),
        ("Execute", "other", 1.0),
    ] {
        let sessions = published(
            &registry,
            SESSIONS,
            &[("command", command), ("state", state)],
        )?;
        anyhow::ensure!(
            sessions >= at_least,
            "{command}/{state}: {sessions} sessions, at least {at_least} expected"
        );
    }
    let longest = published(&registry, LONGEST_STATEMENT, &[])?;
    anyhow::ensure!(longest >= 1.0, "the longest statement reads {longest} s");

    // Transactions: what the server says when asked directly, which holds at least the
    // three opened here (the writer, the reader, and the one behind the row lock).
    for (state, reported, at_least) in [
        ("running", "RUNNING", 2.0),
        ("lock_wait", "LOCK WAIT", 1.0),
        ("rolling_back", "ROLLING BACK", 0.0),
        ("committing", "COMMITTING", 0.0),
    ] {
        let transactions = published(&registry, TRANSACTIONS, &[("state", state)])?;
        let on_server = server_count(
            admin,
            &format!(
                "SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_state = '{reported}'"
            ),
        )
        .await?;
        anyhow::ensure!(
            (transactions - on_server).abs() < f64::EPSILON && transactions >= at_least,
            "{state}: {transactions} published, {on_server} on the server, \
             at least {at_least} expected"
        );
    }
    let idle = published(&registry, IDLE_IN_TRANSACTION, &[])?;
    let idle_on_server = server_count(
        admin,
        "SELECT COUNT(*) FROM information_schema.INNODB_TRX t
         JOIN information_schema.PROCESSLIST p ON p.ID = t.trx_mysql_thread_id
         WHERE p.COMMAND = 'Sleep'",
    )
    .await?;
    anyhow::ensure!(
        (idle - idle_on_server).abs() < f64::EPSILON && idle >= 2.0,
        "{idle} sessions idle in a transaction published, {idle_on_server} on the server"
    );

    let oldest = published(&registry, OLDEST_TRANSACTION, &[])?;
    anyhow::ensure!(oldest >= 1.0, "the oldest transaction reads {oldest} s");
    for seconds in ["60", "300", "3600"] {
        let older = published(&registry, TRANSACTIONS_OLDER_THAN, &[("seconds", seconds)])?;
        anyhow::ensure!(older >= 0.0, "{older} transactions older than {seconds} s");
    }
    Ok(oldest)
}

/// The age of the oldest transaction, read through a session whose time zone is nine
/// hours ahead of the server's.
async fn oldest_from_another_time_zone() -> Result<f64> {
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::raw_sql("SET time_zone = '+09:00'")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(exporter_options()?)
        .await?;
    let collector = ActivityCollector::new();
    let registry = Registry::new();
    collector.register_metrics(&registry)?;
    let collected = collector.collect(&pool).await;
    pool.close().await;
    collected?;
    published(&registry, OLDEST_TRANSACTION, &[])
}

async fn scenario(admin: &MySqlPool) -> Result<()> {
    create_fixture(admin).await?;
    let held = open_sessions(admin).await?;
    // Long enough for a whole second to show on every clock involved.
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let pool = exporter_pool().await?;
    let checked = check_sessions(admin, &pool).await;
    pool.close().await;
    let oldest = checked?;

    // `trx_started` is in the server's time zone whatever the session's is. A session
    // nine hours ahead must read the same age, not 32400 seconds more.
    let from_afar = oldest_from_another_time_zone().await?;
    anyhow::ensure!(
        (from_afar - oldest).abs() <= 5.0,
        "the oldest transaction is {oldest} s old, and {from_afar} s from another time zone"
    );
    drop(held);
    Ok(())
}

#[tokio::test]
async fn test_activity_collector_describes_sessions_in_known_states() -> Result<()> {
    let admin = common::create_test_pool().await?;
    let checked = scenario(&admin).await;
    // Also after a failure: the sessions hold locks and must not outlive the test.
    let dropped = drop_fixture(&admin).await;
    admin.close().await;
    match (checked, dropped) {
        (Err(failed), Err(cleanup)) => {
            Err(failed.context(format!("and the fixture could not be dropped: {cleanup:#}")))
        }
        (checked, dropped) => checked.and(dropped),
    }
}

/// A transaction's start as the server reports it (a time of day in `America/New_York`),
/// the moment it is looked at (seconds since the epoch), and its age then.
const AGES_ACROSS_CLOCK_CHANGES: [(&str, &str, i64, i64); 5] = [
    (
        "an ordinary day: 12:00 seen at 12:05",
        "2026-07-01 12:00:00",
        1_782_921_900,
        300,
    ),
    (
        "clocks go back: 00:30 seen at 03:30, four hours later",
        "2026-11-01 00:30:00",
        1_793_521_800,
        14_400,
    ),
    (
        "clocks go forward: 01:30 seen at 03:30, one hour later",
        "2026-03-08 01:30:00",
        1_772_955_000,
        3_600,
    ),
    // The error that is left, and documented: the hour from 01:00 happens twice that
    // night, and the server does not say which of the two a start belongs to. It is taken
    // for the second. A transaction of the first then reads an hour too young...
    (
        "the repeated hour: the first 01:30 seen at the second 01:40, 70 minutes later",
        "2026-11-01 01:30:00",
        1_793_515_200,
        600,
    ),
    // ...and until the second 01:30 its start seems to lie ahead. Never a negative age.
    (
        "the repeated hour: the first 01:30 seen at the second 01:10, 40 minutes later",
        "2026-11-01 01:30:00",
        1_793_513_400,
        0,
    ),
];

async fn ages_across_clock_changes(conn: &mut MySqlConnection) -> Result<()> {
    // The server's zone must be the one the cases are written for: four hours behind UTC
    // in summer, five in winter.
    let offsets = sqlx::query_as::<_, (i64, i64)>(
        "SELECT TIMESTAMPDIFF(HOUR, CONVERT_TZ('2026-07-01 12:00:00', 'SYSTEM', '+00:00'),
                              '2026-07-01 12:00:00'),
                TIMESTAMPDIFF(HOUR, CONVERT_TZ('2026-12-01 12:00:00', 'SYSTEM', '+00:00'),
                              '2026-12-01 12:00:00')",
    )
    .fetch_one(&mut *conn)
    .await?;
    anyhow::ensure!(
        offsets == (-4, -5),
        "the server is not in America/New_York: its offsets are {offsets:?}"
    );

    // A session in yet another zone, as in the first test: it must change nothing.
    sqlx::raw_sql("SET time_zone = '+09:00'")
        .execute(&mut *conn)
        .await?;
    for (what, started, seen_at, expected) in AGES_ACROSS_CLOCK_CHANGES {
        // `SET timestamp` is the session's clock: `UTC_TIMESTAMP()` and `NOW()` follow it.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET timestamp = {seen_at}")))
            .execute(&mut *conn)
            .await?;
        let age = transaction_age_sql(&format!("'{started}'"));
        let seconds = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST({age} AS SIGNED)"
        )))
        .fetch_one(&mut *conn)
        .await?;
        anyhow::ensure!(
            seconds == expected,
            "{what}: the age reads {seconds} s, not {expected} s"
        );
    }
    Ok(())
}

/// `INNODB_TRX.trx_started` is a time of day in the server's time zone. Where that zone
/// has daylight saving, the difference between two times of day is not the time that
/// passed between them.
#[tokio::test]
async fn transaction_age_is_the_time_that_passed_across_a_change_of_the_clocks() -> Result<()> {
    let test = "transaction_age_is_the_time_that_passed_across_a_change_of_the_clocks";
    let Some(runtime) = common::containers::Runtime::for_test(test)? else {
        return Ok(());
    };
    let server = runtime
        .start("11.8", &["--env", "TZ=America/New_York"], &["mariadbd"])
        .await?;
    let pool = server.pool("mysql").await?;
    let mut conn = pool.acquire().await?;
    let checked = ages_across_clock_changes(&mut conn).await;
    drop(conn);
    pool.close().await;
    checked
}
