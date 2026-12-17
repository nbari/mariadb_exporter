//! Issue #19: renewed TLS files must be read without restarting the exporter.
//!
//! The server changes to a certificate issued by another authority and trusts only the
//! client certificates of that one, as it does when its certificates are rotated, and the
//! files named by `ssl-ca`, `ssl-cert` and `ssl-key` are replaced. Before that, a file
//! that is not a certificate must leave the working connection settings alone. The
//! exporter's account is at its connection limit while the renewed files are verified,
//! as the documented account is whenever the pool holds its three sessions. A real
//! subprocess isolates the exporter's process-wide connection configuration.
#![cfg(unix)]

mod common;

use anyhow::{Context, Result, bail, ensure};
use common::containers::{MariaDb, Runtime, container_start_failed};
use mariadb_exporter::collectors::COLLECTOR_NAMES;
use sqlx::{
    Connection, MySqlConnection, MySqlPool,
    mysql::{MySqlConnectOptions, MySqlSslMode},
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use ulid::Ulid;

const TEST: &str = "renewed_tls_files_are_read_without_a_restart";

/// The exporter's account: it must present a certificate the server trusts, and may
/// have as many sessions as the exporter's pool holds.
const ACCOUNT: &str = "mdbexp_tls";
const PASSWORD: &str = "mdbexp-tls";
const ACCOUNT_LIMIT: usize = 3;

/// The exporter compares the files every ten seconds, so a change takes that long to
/// show, and twice that when a check falls between two of the renames.
const NOTICED_WITHIN: Duration = Duration::from_secs(45);

/// Two authorities with the same subject, as a recreated server has, each with a server
/// certificate and a client certificate. The server starts with the first set.
///
/// The client certificates get an extension so that they are X.509 v3: rustls refuses to
/// present a v1 certificate (`UnsupportedCertVersion`).
const STARTUP: &str = r"
    cd /tmp
    printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\n' > san.cnf
    printf 'extendedKeyUsage=clientAuth\n' > client.cnf
    for name in a b; do
        openssl req -new -x509 -nodes -newkey rsa:2048 -days 1 \
            -subj /CN=mariadb-exporter-test-ca -keyout ca-$name.key -out ca-$name.crt
        openssl req -new -nodes -newkey rsa:2048 \
            -subj /CN=localhost -keyout server-$name.key -out server-$name.csr
        openssl x509 -req -in server-$name.csr -CA ca-$name.crt -CAkey ca-$name.key \
            -CAcreateserial -days 1 -extfile san.cnf -out server-$name.crt
        openssl req -new -nodes -newkey rsa:2048 \
            -subj /CN=exporter-$name -keyout client-$name.key -out client-$name.csr
        openssl x509 -req -in client-$name.csr -CA ca-$name.crt -CAkey ca-$name.key \
            -CAcreateserial -days 1 -extfile client.cnf -out client-$name.crt
    done
    cp server-a.crt server.crt
    cp server-a.key server.key
    cp ca-a.crt ca.crt
    chown mysql:mysql /tmp/*.crt /tmp/*.key
    chmod 600 /tmp/server*.key /tmp/ca-*.key
    exec docker-entrypoint.sh mariadbd \
        --ssl-cert=/tmp/server.crt --ssl-key=/tmp/server.key --ssl-ca=/tmp/ca.crt
";

/// A directory of its own for the test, removed with it.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "mariadb-exporter-tls-rotation-{}",
            Ulid::generate().to_string().to_ascii_lowercase()
        ));
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The three files of the exporter's DSN.
struct TlsFiles {
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
}

impl TlsFiles {
    /// Puts the files of authority `name` (`a` or `b`) in place.
    fn install(&self, server: &MariaDb, name: &str) -> Result<()> {
        replace_file(&self.ca, &server.exec(&format!("cat /tmp/ca-{name}.crt"))?)?;
        replace_file(
            &self.cert,
            &server.exec(&format!("cat /tmp/client-{name}.crt"))?,
        )?;
        replace_file(
            &self.key,
            &server.exec(&format!("cat /tmp/client-{name}.key"))?,
        )
    }
}

/// Replace a mounted file the way a kubelet does: the new content appears at once.
fn replace_file(path: &Path, content: &str) -> Result<()> {
    let staged = path.with_extension("new");
    std::fs::write(&staged, content)?;
    std::fs::rename(&staged, path)?;
    Ok(())
}

fn has_series(body: &str, series: &str) -> bool {
    body.lines().any(|line| line.starts_with(series))
}

struct Exporter {
    client: reqwest::Client,
    base_url: String,
    logs: PathBuf,
}

impl Exporter {
    async fn health(&self) -> Result<u16> {
        let response = self
            .client
            .get(format!("{}/health", self.base_url))
            .send()
            .await?;
        Ok(response.status().as_u16())
    }

    async fn metrics(&self) -> Result<String> {
        let response = self
            .client
            .get(format!("{}/metrics", self.base_url))
            .send()
            .await?;
        Ok(response.text().await?)
    }

    async fn assert_up(&self, when: &str) -> Result<()> {
        let body = self.metrics().await?;
        ensure!(
            has_series(&body, "mariadb_up 1"),
            "{when}: the exporter must reach MariaDB:\n{body}"
        );
        let health = self.health().await?;
        ensure!(health == 200, "{when}: /health answered {health}");
        Ok(())
    }

    /// Waits until `/metrics` has `series`.
    async fn wait_for(&self, series: &str, limit: Duration, why: &str) -> Result<()> {
        timeout(limit, async {
            loop {
                if let Ok(body) = self.metrics().await
                    && has_series(&body, series)
                {
                    return;
                }
                sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .with_context(|| why.to_string())
    }

    /// Waits until the exporter has logged one of `lines`.
    async fn wait_for_log(&self, lines: &[&str], why: &str) -> Result<()> {
        timeout(NOTICED_WITHIN, async {
            loop {
                let logs = std::fs::read_to_string(&self.logs)?;
                if lines.iter().any(|line| logs.contains(line)) {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .with_context(|| why.to_string())?
    }
}

/// Sessions that are open keep working whatever the files say; close the exporter's so
/// that the next scrape has to connect.
async fn close_exporter_sessions(admin: &MySqlPool) -> Result<()> {
    let sessions: Vec<u64> = sqlx::query_scalar(
        "SELECT CAST(ID AS UNSIGNED) FROM information_schema.PROCESSLIST WHERE USER = ?",
    )
    .bind(ACCOUNT)
    .fetch_all(admin)
    .await?;
    for session in sessions {
        // One that ended meanwhile is what was asked for.
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!("KILL {session}")))
            .execute(admin)
            .await;
    }
    Ok(())
}

/// A file that cannot open a connection must not cost the exporter the connector it has.
async fn unusable_file_is_not_put_into_use(
    exporter: &Exporter,
    admin: &MySqlPool,
    files: &TlsFiles,
) -> Result<()> {
    let usable = std::fs::read_to_string(&files.ca)?;
    replace_file(
        &files.ca,
        "-----BEGIN CERTIFICATE-----\nnot a certificate\n",
    )?;
    exporter
        .wait_for_log(
            &["TLS files are not in use", "not verified yet"],
            "the exporter did not report the unusable CA file",
        )
        .await?;

    close_exporter_sessions(admin).await?;
    exporter
        .assert_up("with a CA file that is not a certificate")
        .await?;
    replace_file(&files.ca, &usable)
}

/// Takes every session the exporter's account may have, with the certificate of
/// authority `b`.
async fn occupy_the_account(server: &MariaDb) -> Result<Vec<MySqlConnection>> {
    let options = MySqlConnectOptions::new()
        .host(&server.host)
        .port(server.port)
        .username(ACCOUNT)
        .password(PASSWORD)
        .ssl_mode(MySqlSslMode::Required)
        .ssl_client_cert_from_pem(server.exec("cat /tmp/client-b.crt")?)
        .ssl_client_key_from_pem(server.exec("cat /tmp/client-b.key")?);
    let mut sessions = Vec::new();
    for _ in 0..ACCOUNT_LIMIT {
        sessions.push(MySqlConnection::connect_with(&options).await?);
    }
    let Err(refused) = MySqlConnection::connect_with(&options).await else {
        bail!("the account took more than {ACCOUNT_LIMIT} sessions");
    };
    ensure!(
        refused.to_string().contains("1226"),
        "one session too many is refused for another reason: {refused}"
    );
    Ok(sessions)
}

async fn rotate(
    exporter: &Exporter,
    server: &MariaDb,
    admin: &MySqlPool,
    files: &TlsFiles,
) -> Result<()> {
    timeout(Duration::from_secs(30), async {
        while exporter.health().await.ok() != Some(200) {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("exporter did not become healthy")?;
    exporter.assert_up("before the rotation").await?;

    unusable_file_is_not_put_into_use(exporter, admin, files).await?;

    // The server changes to the certificate of the other authority, and from now on
    // trusts the client certificates of that one only.
    server.exec(
        "cp /tmp/server-b.crt /tmp/server.crt && cp /tmp/server-b.key /tmp/server.key \
         && cp /tmp/ca-b.crt /tmp/ca.crt",
    )?;
    sqlx::query("FLUSH SSL").execute(admin).await?;
    close_exporter_sessions(admin).await?;

    // The exporter's CA file still holds the first authority, so it must refuse the
    // server now. This also proves that the server really changed.
    exporter
        .wait_for(
            "mariadb_up 0",
            Duration::from_secs(30),
            "the exporter kept trusting a certificate its CA file does not cover",
        )
        .await?;
    ensure!(exporter.health().await? == 503);

    // The renewed files arrive under the same names while the account has all the
    // sessions it may have. No restart: the exporter notices them and verifies them with
    // a connection the server refuses for the limit alone, which is proof enough.
    let occupying = occupy_the_account(server).await?;
    files.install(server, "b")?;
    exporter
        .wait_for_log(
            &["TLS files changed"],
            "the exporter did not put the renewed files into use while its account was at \
             its connection limit",
        )
        .await?;
    let body = exporter.metrics().await?;
    ensure!(
        has_series(&body, "mariadb_up 0"),
        "the account is full, so the exporter cannot have a session yet:\n{body}"
    );

    // With room in the account again, scrapes work again.
    for session in occupying {
        session.close().await?;
    }
    exporter
        .wait_for(
            "mariadb_up 1",
            Duration::from_secs(30),
            "the exporter did not connect with the renewed files",
        )
        .await?;
    exporter.assert_up("after the files were renewed").await?;
    // And it keeps working: the renewed connector is kept, not rebuilt per scrape.
    close_exporter_sessions(admin).await?;
    exporter.assert_up("on a new connection after that").await
}

async fn scenario(server: &MariaDb) -> Result<()> {
    let admin = server.pool("mysql").await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE USER '{ACCOUNT}'@'%' IDENTIFIED BY '{PASSWORD}' REQUIRE X509
             WITH MAX_USER_CONNECTIONS {ACCOUNT_LIMIT};
         GRANT SELECT, PROCESS, REPLICA MONITOR ON *.* TO '{ACCOUNT}'@'%'"
    )))
    .execute(&admin)
    .await?;

    let tls_dir = TempDir::new()?;
    let files = TlsFiles {
        ca: tls_dir.0.join("ca.crt"),
        cert: tls_dir.0.join("tls.crt"),
        key: tls_dir.0.join("tls.key"),
    };
    files.install(server, "a")?;
    // The server's certificate is for `localhost`; the server is reached by whatever
    // address the container runtime publishes, so the name to verify is given.
    let dsn = format!(
        "mysql://{ACCOUNT}:{PASSWORD}@{}:{}/mysql?ssl-mode=VERIFY_IDENTITY&tls-sni-servername=localhost&ssl-ca={}&ssl-cert={}&ssl-key={}",
        server.host,
        server.port,
        files.ca.display(),
        files.cert.display(),
        files.key.display()
    );

    let exporter_port = common::get_available_port();
    let logs = tls_dir.0.join("exporter.log");
    let output = std::fs::File::create(&logs)?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_mariadb_exporter"));
    // Only the child environment changes; no process-global test configuration races.
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("MARIADB_EXPORTER_") || key.starts_with("OTEL_"))
        {
            command.env_remove(key);
        }
    }
    command.args([
        "-v",
        "--listen",
        "127.0.0.1",
        "--port",
        &exporter_port.to_string(),
    ]);
    for name in COLLECTOR_NAMES {
        command.arg(format!("--no-collector.{name}"));
    }
    command.arg("--collector.default");
    let mut child = command
        .env("MARIADB_EXPORTER_DSN", &dsn)
        .env("NO_COLOR", "1")
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::from(output))
        .kill_on_drop(true)
        .spawn()?;

    let exporter = Exporter {
        client: reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()?,
        base_url: format!("http://127.0.0.1:{exporter_port}"),
        logs: logs.clone(),
    };
    let outcome = timeout(
        Duration::from_secs(240),
        rotate(&exporter, server, &admin, &files),
    )
    .await
    .context("TLS rotation scenario timed out")
    .and_then(std::convert::identity);

    let stopped = child.kill().await;
    let exporter_logs = std::fs::read_to_string(&logs)?;
    admin.close().await;
    outcome.with_context(|| format!("exporter logs:\n{exporter_logs}"))?;
    stopped?;
    ensure!(
        exporter_logs.contains("TLS files changed"),
        "the exporter must say that it read the renewed files:\n{exporter_logs}"
    );
    // What a file holds is nobody's business but the connector's: neither the text of a
    // certificate or key, nor the bytes of one as numbers.
    for quoted in ["-----BEGIN", "not a certificate", "[45, 45"] {
        ensure!(
            !exporter_logs.contains(quoted),
            "the exporter printed the contents of a TLS file ({quoted:?}):\n{exporter_logs}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn renewed_tls_files_are_read_without_a_restart() -> Result<()> {
    let Some(runtime) = Runtime::for_test(TEST)? else {
        return Ok(());
    };
    let mut started = None;
    for attempt in 1..=3 {
        match runtime
            .start("11.8", &["--entrypoint", "sh"], &["-ec", STARTUP])
            .await
        {
            Ok(server) => {
                started = Some(server);
                break;
            }
            Err(error) if attempt < 3 => {
                eprintln!(
                    "starting MariaDB for {TEST} failed (attempt {attempt}/3): {error}; retrying"
                );
                sleep(Duration::from_secs(attempt * 5)).await;
            }
            Err(error) => container_start_failed(TEST, &error)?,
        }
    }
    // Once a server runs, a failure of the fixture or the scenario must not be skipped.
    let Some(server) = started else {
        return Ok(());
    };
    if let Err(error) = scenario(&server).await {
        bail!("{error:#}\nMariaDB logs:\n{}", server.logs()?);
    }
    Ok(())
}
