//! The grants the documentation gives the exporter user must be enough for the statements
//! the collectors send.
//!
//! A collector that is denied a statement publishes nothing, by design, so a missing
//! privilege does not show as an error: the series are absent. The instructions granted
//! `REPLICATION CLIENT` for the replica status, which stopped being enough in `MariaDB`
//! 10.5.9, and nothing noticed.
use anyhow::{Context as _, Result, ensure};
use mariadb_exporter::collectors::util::mysql_error_number;
use sqlx::{
    Connection as _,
    mysql::{MySqlConnectOptions, MySqlConnection},
};
use std::str::FromStr as _;

mod common;

const README: &str = include_str!("../README.md");
const SETUP_SCRIPT: &str = include_str!("../scripts/setup-exporter-user.sql");
const DEVCONTAINER: &str = include_str!("../.devcontainer/init-db.sql");

/// Statements that ask for a privilege of their own. Each may fail for another reason on
/// the test server (no binary log, for example); only "access denied" says a grant is
/// missing.
const PRIVILEGED_STATEMENTS: &[&str] = &[
    "SHOW ENGINE INNODB STATUS",
    "SHOW BINARY LOGS",
    "SHOW ALL SLAVES STATUS",
    "SHOW SLAVE STATUS",
    "SHOW REPLICA STATUS",
    "SELECT COUNT(*) FROM information_schema.PROCESSLIST",
    "SELECT COUNT(*) FROM information_schema.INNODB_TRX",
    "SELECT COUNT(*) FROM mysql.innodb_index_stats",
    "SELECT COUNT(*) FROM information_schema.tables",
];

/// Database, table, specific-privilege and routine "access denied" errors.
const ACCESS_DENIED: &[u16] = &[1044, 1142, 1227, 1370];

/// The privilege lists of the `GRANT … ON *.* TO 'exporter'@…` statements in `text`.
fn exporter_grants(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|line| {
            let statement = line.trim().strip_prefix("GRANT ")?;
            let (privileges, grantee) = statement.split_once(" ON *.* TO ")?;
            grantee.starts_with("'exporter'@").then_some(privileges)
        })
        .collect()
}

fn documented_privileges() -> Result<&'static str> {
    let script = exporter_grants(SETUP_SCRIPT);
    let [privileges] = script.as_slice() else {
        anyhow::bail!("expected one GRANT in scripts/setup-exporter-user.sql: {script:?}");
    };
    Ok(privileges)
}

#[test]
fn every_document_grants_the_same_privileges() -> Result<()> {
    let privileges = documented_privileges()?;
    for (name, text, statements) in [
        ("README.md", README, 2),
        (".devcontainer/init-db.sql", DEVCONTAINER, 1),
    ] {
        let grants = exporter_grants(text);
        ensure!(
            grants.len() == statements,
            "expected {statements} exporter GRANT statement(s) in {name}: {grants:?}"
        );
        for grant in grants {
            ensure!(
                grant == privileges,
                "{name} grants `{grant}`, scripts/setup-exporter-user.sql grants `{privileges}`"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn documented_grants_allow_the_statements_the_collectors_send() -> Result<()> {
    let privileges = documented_privileges()?;
    let admin = common::create_test_pool().await?;
    let user = format!("grants_{}", std::process::id());

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE OR REPLACE USER '{user}'@'%' IDENTIFIED BY 'grants'; \
         GRANT {privileges} ON *.* TO '{user}'@'%'"
    )))
    .execute(&admin)
    .await
    .context("the documented GRANT must be accepted by the server")?;

    let checked = async {
        let options = MySqlConnectOptions::from_str(&common::get_test_dsn())?
            .username(&user)
            .password("grants");
        let mut exporter = MySqlConnection::connect_with(&options).await?;
        let mut denied = Vec::new();
        for statement in PRIVILEGED_STATEMENTS {
            if let Err(error) = sqlx::raw_sql(*statement).execute(&mut exporter).await
                && mysql_error_number(&error).is_some_and(|code| ACCESS_DENIED.contains(&code))
            {
                denied.push(format!("{statement}: {error}"));
            }
        }
        exporter.close().await?;
        ensure!(
            denied.is_empty(),
            "`GRANT {privileges}` does not allow: {denied:#?}"
        );
        Ok(())
    }
    .await;

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP USER '{user}'@'%'")))
        .execute(&admin)
        .await?;
    checked
}
