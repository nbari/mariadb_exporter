#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]
use anyhow::{Context as _, Result};
use mariadb_exporter::collectors::config::CollectorConfig;
use secrecy::SecretString;
use sqlx::{
    Connection as _,
    mysql::{MySqlConnectOptions, MySqlConnection},
};
use std::{
    str::FromStr as _,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpSocket, TcpStream},
};

mod common;

/// What the relay saw of the connections whose `VERSION()` query it held.
#[derive(Default)]
struct HeldQueries {
    /// Connections whose query was held.
    held: AtomicUsize,
    /// Those that the client closed while its query was still unanswered.
    closed_by_client: AtomicUsize,
}

/// Forwards connections to `upstream`, except that a client packet that mentions
/// `VERSION()` is never delivered: the server completes the handshake and then, as far as
/// the client can tell, stops answering.
async fn relay_that_holds_version_queries(upstream: String) -> Result<(u16, Arc<HeldQueries>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(HeldQueries::default());
    tokio::spawn({
        let seen = Arc::clone(&seen);
        async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(relay_one(client, upstream.clone(), Arc::clone(&seen)));
            }
        }
    });
    Ok((port, seen))
}

async fn relay_one(client: TcpStream, upstream: String, seen: Arc<HeldQueries>) {
    let Ok(server) = TcpStream::connect(&upstream).await else {
        return;
    };
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let answers = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
    });
    // A packet is a three-byte length, a sequence number and the payload.
    loop {
        let mut header = [0_u8; 4];
        if from_client.read_exact(&mut header).await.is_err() {
            break;
        }
        let [low, middle, high, _sequence] = header;
        let length = usize::from(low) | usize::from(middle) << 8 | usize::from(high) << 16;
        let mut payload = vec![0_u8; length];
        if from_client.read_exact(&mut payload).await.is_err() {
            break;
        }
        if payload.windows(9).any(|window| window == b"VERSION()") {
            seen.held.fetch_add(1, Ordering::SeqCst);
            // Say nothing more, and swallow what the client still sends (a ping, for
            // example) until it closes the connection.
            let mut ignored = [0_u8; 512];
            while matches!(from_client.read(&mut ignored).await, Ok(read) if read > 0) {}
            seen.closed_by_client.fetch_add(1, Ordering::SeqCst);
            break;
        }
        if to_server.write_all(&header).await.is_err()
            || to_server.write_all(&payload).await.is_err()
        {
            break;
        }
    }
    answers.abort();
}

/// The address of the test server, and the test DSN sent through `port` on this host
/// instead, in plain text so the relay can read the packets (the test account must be
/// allowed to connect without TLS). `None` when the test DSN uses a Unix socket, which
/// `SQLx` prefers to the host and the relay cannot forward.
fn through_relay(port: u16) -> Result<Option<(String, String)>> {
    let test_dsn = common::get_test_dsn();
    if MySqlConnectOptions::from_str(&test_dsn)?
        .get_socket()
        .is_some()
    {
        return Ok(None);
    }
    let mut dsn = url::Url::parse(&test_dsn)?;
    let Some(host) = dsn.host_str().map(str::to_string) else {
        return Ok(None);
    };
    let upstream = format!("{host}:{}", dsn.port().unwrap_or(3306));
    dsn.set_host(Some("127.0.0.1"))?;
    dsn.set_port(Some(port))
        .map_err(|()| anyhow::anyhow!("the test DSN takes no port"))?;
    let kept: Vec<(String, String)> = dsn
        .query_pairs()
        .filter(|(key, _)| key != "ssl-mode" && key != "sslmode")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    dsn.query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .append_pair("ssl-mode", "DISABLED");
    Ok(Some((upstream, dsn.to_string())))
}

#[tokio::test]
async fn test_exporter_starts_when_db_is_down() -> Result<()> {
    let port = common::get_available_port();

    // Use an invalid DSN that will definitely fail to connect (wrong port)
    let dsn = SecretString::from("mysql://root:root@127.0.0.1:12345/mysql");

    let handle = tokio::spawn(async move {
        mariadb_exporter::exporter::new(
            port,
            None,
            dsn,
            CollectorConfig::new().with_enabled(&["default".to_string(), "exporter".to_string()]),
        )
        .await
    });

    // Wait for server to start. It should start even if DB is down.
    assert!(
        common::wait_for_server(port, 50).await,
        "Server failed to start on port {port} when DB is down"
    );

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/metrics", common::get_test_url(port)))
        .send()
        .await?;

    // Status should be 200 OK
    assert_eq!(response.status(), 200);

    let body = response.text().await?;

    // mariadb_up should be 0
    assert!(
        body.contains("mariadb_up 0"),
        "Output should contain 'mariadb_up 0', got: {body}"
    );

    // DB-dependent metrics should be omitted (not present at all)
    // For example, StatusCollector metrics
    assert!(
        !body.contains("mariadb_global_status_uptime_seconds"),
        "Status metrics should be omitted when DB is down"
    );

    // Exporter-specific metrics should still be present
    assert!(
        body.contains("mariadb_exporter_build_info"),
        "Build info should be present"
    );
    assert!(
        body.contains("mariadb_exporter_scrapes_total"),
        "Scrapes total should be present"
    );

    handle.abort();

    Ok(())
}

/// The reason `/livez` exists: with `MariaDB` unreachable, `/health` answers 503 and a
/// liveness probe on it would restart the exporter, which is still able to answer
/// `/metrics` with `mariadb_up 0`.
#[tokio::test]
async fn test_livez_stays_ok_when_db_is_down() -> Result<()> {
    // A bound socket that does not listen: connections are refused, and nothing else can
    // take the port while the test runs.
    let reserved = TcpSocket::new_v4()?;
    reserved.bind("127.0.0.1:0".parse()?)?;
    let unavailable_db_port = reserved.local_addr()?.port();
    let dsn = SecretString::from(format!(
        "mysql://root:root@127.0.0.1:{unavailable_db_port}/mysql"
    ));
    let (port, handle) = common::start_exporter_with_retry(
        dsn,
        CollectorConfig::new().with_enabled(&["default".to_string(), "exporter".to_string()]),
    )
    .await?;

    let client = reqwest::Client::new();
    let base = common::get_test_url(port);

    let live = client.get(format!("{base}/livez")).send().await?;
    assert_eq!(live.status(), 200, "liveness must not depend on MariaDB");

    let health = client.get(format!("{base}/health")).send().await?;
    assert_eq!(health.status(), 503, "readiness reflects the database");
    let body: serde_json::Value = health.json().await?;
    assert_eq!(
        body.get("database").and_then(serde_json::Value::as_str),
        Some("error")
    );

    let metrics = client.get(format!("{base}/metrics")).send().await?;
    assert_eq!(metrics.status(), 200);
    let body = metrics.text().await?;
    assert!(
        body.lines().any(|line| line == "mariadb_up 0"),
        "the running exporter keeps reporting the outage: {body}"
    );

    handle.abort();
    drop(reserved);
    Ok(())
}

/// A server that accepts the connection and then stops answering must not keep the
/// exporter from serving: the version lookup at startup runs before the listener is
/// bound, and the pool's acquire timeout does not cover a query on a connection it
/// already handed out. Without a bound on that lookup the port never opens, and a
/// liveness probe on `/livez` restarts the exporter although nothing is wrong with it.
///
/// Giving up must also close that connection. Left to the pool, it would be pinged
/// before reuse, on a server that does not answer, and keep one of the three slots.
#[tokio::test]
async fn test_exporter_serves_livez_while_the_startup_query_is_stalled() -> Result<()> {
    let Some((upstream, _)) = through_relay(0)? else {
        eprintln!("skipped: the test DSN uses a Unix socket, which the relay cannot forward");
        return Ok(());
    };
    let (relay_port, seen) = relay_that_holds_version_queries(upstream).await?;
    let (_, dsn) = through_relay(relay_port)?.context("the DSN had a host a moment ago")?;

    // The relay really forwards: a query that does not ask for the version is answered.
    let mut direct = MySqlConnection::connect(&dsn).await?;
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut direct)
        .await?;
    assert_eq!(one, 1);
    direct.close().await?;
    assert_eq!(seen.held.load(Ordering::SeqCst), 0);

    let port = common::get_available_port();
    let handle = tokio::spawn({
        let dsn = SecretString::from(dsn);
        async move {
            mariadb_exporter::exporter::new(
                port,
                None,
                dsn,
                CollectorConfig::new().with_enabled(&["exporter".to_string()]),
            )
            .await
        }
    });

    assert!(
        common::wait_for_server(port, 100).await,
        "the exporter must start serving although the startup query never returns"
    );
    let live = reqwest::get(format!("{}/livez", common::get_test_url(port))).await?;
    assert_eq!(live.status(), 200);

    assert_eq!(
        seen.held.load(Ordering::SeqCst),
        1,
        "the relay must have held the exporter's startup query"
    );
    let mut closed = 0;
    for _ in 0..40 {
        closed = seen.closed_by_client.load(Ordering::SeqCst);
        if closed == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        closed, 1,
        "the exporter must close the connection it gave up on, not leave it to the pool"
    );

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn test_exporter_recovery_when_db_comes_up() -> Result<()> {
    // This is harder to test without a real DB that we can start/stop
    // But we can test that it starts with a VALID DSN even if DB is NOT YET ready
    // (though in our test environment it usually IS ready).
    Ok(())
}
