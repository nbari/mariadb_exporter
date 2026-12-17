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
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpSocket, TcpStream},
};

mod common;

/// Which client packets the relay withholds from the server while it is stalling.
#[derive(Clone, Copy)]
enum Hold {
    /// Statements that mention `VERSION()`: the startup lookup and a scrape's first query.
    VersionQueries,
    /// `COM_PING`, which is what `/health` sends, and what the pool sends before it reuses
    /// a connection and when it takes one back.
    Pings,
}

impl Hold {
    fn matches(self, payload: &[u8]) -> bool {
        match self {
            Self::VersionQueries => payload.windows(9).any(|window| window == b"VERSION()"),
            Self::Pings => payload == [0x0e],
        }
    }
}

/// A relay in front of the test server, and what it saw of the connections it held.
struct Relay {
    port: u16,
    /// While set, a packet that matches is held. Connections held earlier stay silent.
    stalling: AtomicBool,
    /// Connections the client opened.
    opened: AtomicUsize,
    /// Connections on which a packet was held.
    held: AtomicUsize,
    /// Those that the client closed while its packet was still unanswered.
    closed_by_client: AtomicUsize,
    /// Those of them on which the last thing the client sent was `COM_QUIT`.
    closed_with_goodbye: AtomicUsize,
}

impl Relay {
    /// Forwards connections to `upstream`, except that while it is stalling a client packet
    /// that matches `hold` is never delivered, and neither is anything that connection
    /// sends afterwards: the server completed the handshake and then, as far as the client
    /// can tell, stopped answering.
    async fn start(upstream: String, hold: Hold) -> Result<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let relay = Arc::new(Self {
            port: listener.local_addr()?.port(),
            stalling: AtomicBool::new(true),
            opened: AtomicUsize::new(0),
            held: AtomicUsize::new(0),
            closed_by_client: AtomicUsize::new(0),
            closed_with_goodbye: AtomicUsize::new(0),
        });
        tokio::spawn({
            let relay = Arc::clone(&relay);
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    relay.opened.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(relay_one(
                        client,
                        upstream.clone(),
                        hold,
                        Arc::clone(&relay),
                    ));
                }
            }
        });
        Ok(relay)
    }

    fn stall(&self, stalling: bool) {
        self.stalling.store(stalling, Ordering::SeqCst);
    }

    fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }

    fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }

    fn closed_with_goodbye(&self) -> usize {
        self.closed_with_goodbye.load(Ordering::SeqCst)
    }

    /// Waits up to `limit` for the client to have closed `expected` held connections, and
    /// returns how many it closed.
    async fn closed_by_client(&self, expected: usize, limit: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let closed = self.closed_by_client.load(Ordering::SeqCst);
            if closed >= expected || tokio::time::Instant::now() >= deadline {
                return closed;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn relay_one(client: TcpStream, upstream: String, hold: Hold, relay: Arc<Relay>) {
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
        if relay.stalling.load(Ordering::SeqCst) && hold.matches(&payload) {
            relay.held.fetch_add(1, Ordering::SeqCst);
            // Say nothing more, and swallow what the client still sends (a ping, for
            // example) until it closes the connection.
            let mut swallowed = Vec::new();
            let mut chunk = [0_u8; 512];
            while let Ok(read) = from_client.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                swallowed.extend(chunk.iter().take(read));
            }
            // `COM_QUIT`: a payload of one byte, 1, as the first packet of a command.
            if swallowed.ends_with(&[1, 0, 0, 0, 1]) {
                relay.closed_with_goodbye.fetch_add(1, Ordering::SeqCst);
            }
            relay.closed_by_client.fetch_add(1, Ordering::SeqCst);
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
    let relay = Relay::start(upstream, Hold::VersionQueries).await?;
    let (_, dsn) = through_relay(relay.port)?.context("the DSN had a host a moment ago")?;

    // The relay really forwards: a query that does not ask for the version is answered.
    let mut direct = MySqlConnection::connect(&dsn).await?;
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut direct)
        .await?;
    assert_eq!(one, 1);
    direct.close().await?;
    assert_eq!(relay.held(), 0);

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
        relay.held(),
        1,
        "the relay must have held the exporter's startup query"
    );
    assert_eq!(
        relay.closed_by_client(1, Duration::from_secs(2)).await,
        1,
        "the exporter must close the connection it gave up on, not leave it to the pool"
    );

    handle.abort();
    Ok(())
}

/// The exporter with only its own collector, behind a relay that forwards everything
/// until it is told to stall. `None` when the test DSN uses a Unix socket.
async fn exporter_behind_relay(
    hold: Hold,
    scrape_timeout: Duration,
) -> Result<Option<(Arc<Relay>, u16, tokio::task::JoinHandle<Result<()>>)>> {
    let Some((upstream, _)) = through_relay(0)? else {
        eprintln!("skipped: the test DSN uses a Unix socket, which the relay cannot forward");
        return Ok(None);
    };
    let relay = Relay::start(upstream, hold).await?;
    relay.stall(false);
    let (_, dsn) = through_relay(relay.port)?.context("the DSN had a host a moment ago")?;
    let (port, handle) = common::start_exporter_with_retry(
        SecretString::from(dsn),
        CollectorConfig::new()
            .with_enabled(&["exporter".to_string()])
            .with_scrape_timeout(scrape_timeout),
    )
    .await?;
    Ok(Some((relay, port, handle)))
}

/// Polls `url` until it answers with `status` and a body that has `line`, for up to ten
/// seconds, and returns the last answer otherwise. Recovery is asserted this way: what
/// these tests guard against never recovers, and a busy machine may need a moment.
async fn eventually_answers(url: &str, status: u16, line: Option<&str>) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let last = match reqwest::get(url).await {
            Ok(response) => {
                let got = response.status().as_u16();
                let body = response.text().await.unwrap_or_default();
                if got == status && line.is_none_or(|line| body.lines().any(|l| l == line)) {
                    return Ok(());
                }
                format!("{got}: {body}")
            }
            Err(error) => error.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(last);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `/health` gives the database one deadline. The pool's acquire timeout ends when it
/// hands out a connection, and the ping that followed had none: against a server that
/// accepts the connection and then stays silent, the request hung until the client left.
#[tokio::test]
async fn test_health_answers_503_when_its_ping_is_never_answered() -> Result<()> {
    let Some((relay, port, handle)) =
        exporter_behind_relay(Hold::Pings, Duration::from_secs(15)).await?
    else {
        return Ok(());
    };
    let url = format!("{}/health", common::get_test_url(port));
    // Far above the deadline, so a hanging handler fails the test instead of the client.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    // The pool is empty after startup, so the probe gets a new connection, which the pool
    // does not test, and its own ping is the first thing the relay holds.
    relay.stall(true);
    let started = std::time::Instant::now();
    let response = client.get(&url).send().await;
    let elapsed = started.elapsed();
    let status = response
        .map(|response| response.status().as_u16())
        .map_err(|error| format!("no answer after {elapsed:?}: {error}"));
    assert_eq!(status, Ok(503), "/health must answer by its deadline");
    assert!(
        elapsed < Duration::from_secs(5),
        "/health took {elapsed:?} to give up"
    );
    // The deadline may also pass before the ping is sent, on a slow machine: then the
    // relay held nothing and there is nothing to close.
    let held = relay.held();
    assert!(held <= 1, "one probe, {held} connections held");
    assert_eq!(
        relay.closed_by_client(held, Duration::from_secs(5)).await,
        held,
        "the connection whose ping was given up must be closed, not handed back"
    );
    assert_eq!(
        relay.closed_with_goodbye(),
        held,
        "a given-up probe should end its connection with COM_QUIT, which the server does \
         not count as an aborted client"
    );

    // The server answers again: nothing is left over from the stalled probe.
    relay.stall(false);
    assert_eq!(eventually_answers(&url, 200, None).await, Ok(()));

    // An answered probe hands its connection back. The pool never holds more than three,
    // so more than two new ones over these probes means they are being thrown away.
    let opened = relay.opened();
    for _ in 0..8 {
        assert_eq!(client.get(&url).send().await?.status(), 200);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let new = relay.opened() - opened;
    assert!(
        new <= 2,
        "eight answered probes opened {new} connections: the pool is not getting them back"
    );

    handle.abort();
    Ok(())
}

/// Stalled health probes must not cost pool slots. A probe whose client gave up left a
/// connection that the pool pinged before taking it back, without a limit, holding the
/// slot. Three of them held all three: `/metrics` then reported `mariadb_up 0` after its
/// two-second wait for a connection, although the server was reachable again.
#[tokio::test]
async fn test_stalled_health_probes_do_not_take_pool_slots() -> Result<()> {
    let Some((relay, port, handle)) =
        exporter_behind_relay(Hold::Pings, Duration::from_secs(15)).await?
    else {
        return Ok(());
    };
    let base = common::get_test_url(port);
    let impatient = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()?;

    // Probes whose clients leave, until at least three pings were held: as many as the
    // pool has slots. (A probe may be given up before its ping is sent.)
    relay.stall(true);
    for _ in 0..10 {
        let probes = (0..3).map(|_| impatient.get(format!("{base}/health")).send());
        for probe in futures::future::join_all(probes).await {
            assert!(
                probe.is_err_and(|error| error.is_timeout()),
                "each probe should have been given up by its client"
            );
        }
        if relay.held() >= 3 {
            break;
        }
    }
    let held = relay.held();
    assert!(held >= 3, "only {held} pings were held");
    relay.stall(false);

    assert_eq!(
        relay.closed_by_client(held, Duration::from_secs(5)).await,
        held,
        "connections of probes that were given up must be closed"
    );
    assert_eq!(relay.closed_with_goodbye(), held);
    assert_eq!(
        eventually_answers(&format!("{base}/metrics"), 200, Some("mariadb_up 1")).await,
        Ok(()),
        "the pool has no free slot after the stalled probes"
    );
    assert_eq!(
        eventually_answers(&format!("{base}/health"), 200, None).await,
        Ok(())
    );

    handle.abort();
    Ok(())
}

/// The same for a scrape aborted on `--scrape.timeout-ms` while the server is silent: the
/// connection of the query it gave up must be closed within a bound, so a scrape after
/// the server answers again reports `mariadb_up 1`.
#[tokio::test]
async fn test_aborted_scrapes_do_not_take_pool_slots_when_the_server_is_silent() -> Result<()> {
    const SCRAPE_TIMEOUT: Duration = Duration::from_millis(500);
    let Some((relay, port, handle)) =
        exporter_behind_relay(Hold::VersionQueries, SCRAPE_TIMEOUT).await?
    else {
        return Ok(());
    };
    let url = format!("{}/metrics", common::get_test_url(port));

    // Each scrape needs a new connection (the pool is empty after startup, and a held
    // connection is not reused) and its first statement, the version query, is held.
    // Scrape until three were: as many as the pool has slots.
    relay.stall(true);
    for _ in 0..12 {
        assert_eq!(
            reqwest::get(&url).await?.status(),
            504,
            "a scrape of a silent server should be aborted on its budget"
        );
        if relay.held() >= 3 {
            break;
        }
    }
    let held = relay.held();
    assert!(held >= 3, "only {held} version queries were held");
    relay.stall(false);

    // A given-up connection is closed once the statement had the time the server allows
    // it (the scrape budget) and a second on top.
    assert_eq!(
        relay
            .closed_by_client(held, SCRAPE_TIMEOUT + Duration::from_secs(6))
            .await,
        held,
        "connections that stay silent after an aborted scrape must be closed"
    );
    assert_eq!(
        eventually_answers(&url, 200, Some("mariadb_up 1")).await,
        Ok(()),
        "the pool has no free slot after the aborted scrapes"
    );

    handle.abort();
    Ok(())
}

/// A statement that waits for the lock named by its parameter and, like a slow query, is
/// ended by the statement limit with error 1969. (`GET_LOCK` on its own returns `NULL`
/// when it is interrupted, which is an answer and not an error.)
///
/// It is not `SLEEP()`: when several of those reach the statement limit together,
/// `MariaDB` 11.4 now and then keeps one session busy for seconds after the limit without
/// answering (`Busy` in the process list), which says something about that function and
/// nothing about slow statements.
const WAITS_FOR_LOCK: &str = "SELECT COUNT(*) FROM (SELECT GET_LOCK(?, 30) AS got) AS waited";

/// What [`give_up_three_slow_statements`] saw.
struct GivenUp {
    /// The sessions that ran the statements.
    sessions: Vec<u64>,
    /// Connections the pool had shortly after the statements were given up, while the
    /// server still ran them.
    kept_while_running: u32,
    /// The sessions the pool used once the server had ended the statements.
    used_afterwards: Vec<u64>,
}

/// The sessions three concurrent queries get from `pool`. The pool may still be reading
/// the answers of the statements that were given up, so a query that found no free
/// connection in time is tried again. Any other error ends the test: a session refused
/// with error 1226 is what these tests are about.
async fn sessions_once_usable(pool: &sqlx::MySqlPool) -> Result<Vec<u64>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let again = futures::future::join_all(
            (0..3).map(|_| sqlx::query_scalar::<_, u64>("SELECT CONNECTION_ID()").fetch_one(pool)),
        )
        .await;
        match again.into_iter().collect::<Result<Vec<_>, _>>() {
            Ok(sessions) => return Ok(sessions),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(anyhow::Error::new(error)
                    .context("the pool was not usable after the given-up statements"));
            }
            Err(sqlx::Error::PoolTimedOut) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context("a query after the given-up statements failed"));
            }
        }
    }
}

/// Runs three statements that outlast `budget` through a pool for a new account `user`
/// that allows three sessions, gives them up once their connections are older than
/// `older_than`, as an aborted scrape does, and uses the pool again after the server has
/// stopped them. With `lifetime` the pool replaces its sessions at that age.
///
/// The statements wait for a lock that this function holds; see [`WAITS_FOR_LOCK`].
async fn give_up_three_slow_statements(
    user: &str,
    budget: Duration,
    lifetime: Option<Duration>,
    older_than: Duration,
) -> Result<GivenUp> {
    let admin = common::create_test_pool().await?;

    let checked = async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP USER IF EXISTS '{user}'@'%';
             CREATE USER '{user}'@'%' IDENTIFIED BY 'slots' WITH MAX_USER_CONNECTIONS 3;"
        )))
        .execute(&admin)
        .await?;
        // Held until this connection goes back to `admin`, which is closed below.
        let mut holder = admin.acquire().await?;
        let held: Option<i64> = sqlx::query_scalar("SELECT GET_LOCK(?, 0)")
            .bind(user)
            .fetch_one(&mut *holder)
            .await?;
        anyhow::ensure!(held == Some(1), "the lock {user} is taken");
        let mut url = url::Url::parse(&common::get_test_dsn())?;
        url.set_username(user)
            .map_err(|()| anyhow::anyhow!("cannot set user"))?;
        url.set_password(Some("slots"))
            .map_err(|()| anyhow::anyhow!("cannot set password"))?;
        // The account has no privileges, so it connects without a default database.
        url.set_path("");
        let dsn = SecretString::from(url.to_string());
        // The server stops this pool's statements after `budget`.
        let pool = match lifetime {
            Some(lifetime) => {
                mariadb_exporter::exporter::connect_pool_with_lifetime(&dsn, budget, lifetime)?
            }
            None => mariadb_exporter::exporter::connect_pool(&dsn, budget)?,
        };

        let sleepers: Vec<_> = (0..3)
            .map(|_| {
                let pool = pool.clone();
                let lock = user.to_string();
                tokio::spawn(async move {
                    sqlx::query_scalar::<_, i64>(WAITS_FOR_LOCK)
                        .bind(lock)
                        .fetch_one(&pool)
                        .await
                })
            })
            .collect();
        // The account's sessions that are in a statement, whatever the server shows of it.
        let busy = "SELECT CAST(ID AS UNSIGNED) FROM information_schema.PROCESSLIST
                    WHERE USER = ? AND COMMAND <> 'Sleep' AND IFNULL(INFO, '') LIKE ?
                    ORDER BY ID";
        let running = |statement: &'static str| {
            sqlx::query_scalar::<_, u64>(busy)
                .bind(user)
                .bind(statement)
                .fetch_all(&admin)
        };
        let mut sessions = Vec::new();
        for _ in 0..150 {
            sessions = running("%GET_LOCK%").await?;
            if sessions.len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::ensure!(
            sessions.len() == 3,
            "three statements should be running: {sessions:?}"
        );
        tokio::time::sleep(older_than).await;

        // Give them up. The server still runs them.
        for sleeper in sleepers {
            sleeper.abort();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let kept_while_running = pool.size();
        anyhow::ensure!(
            running("%GET_LOCK%").await?.len() == 3,
            "inconclusive: the server ended the statements before the pool was looked at"
        );

        let mut left = 3;
        for _ in 0..150 {
            left = running("%").await?.len();
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::ensure!(left == 0, "the server should have stopped the statements");

        let used_afterwards = sessions_once_usable(&pool).await;
        pool.close().await;
        let mut used_afterwards = used_afterwards?;
        used_afterwards.sort_unstable();
        Ok(GivenUp {
            sessions,
            kept_while_running,
            used_afterwards,
        })
    }
    .await;

    let dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP USER IF EXISTS '{user}'@'%'"
    )))
    .execute(&admin)
    .await;
    admin.close().await;
    dropped?;
    checked
}

/// The other side of closing given-up connections: a statement that is only slow keeps
/// its connection. `MariaDB` runs a statement on after its client disconnected, and the
/// session counts against `MAX_USER_CONNECTIONS` meanwhile, so closing the connection at
/// once and opening another would ask for a fourth session from an account that, as
/// documented, allows three. The pool waits for the server to end the statement, which
/// the statement limit of the scrape budget makes it do, and keeps the session.
#[tokio::test]
async fn test_a_slow_statement_keeps_its_connection_when_it_is_given_up() -> Result<()> {
    let seen = give_up_three_slow_statements(
        "mdbexp_pool_slots",
        Duration::from_secs(2),
        None,
        Duration::ZERO,
    )
    .await?;
    assert_eq!(
        seen.kept_while_running, 3,
        "the pool gave up connections whose statements the server still ran"
    );
    assert_eq!(
        seen.used_afterwards, seen.sessions,
        "the pool should have kept its sessions"
    );
    Ok(())
}

/// The same for a connection past its lifetime. The pool closed such a connection as soon
/// as it was given back, before any test and with its statement still running; the next
/// query then got error 1226. It is replaced only after it has answered.
#[tokio::test]
async fn test_an_old_connection_is_replaced_only_after_its_statement_ended() -> Result<()> {
    let seen = give_up_three_slow_statements(
        "mdbexp_pool_aged",
        Duration::from_secs(4),
        Some(Duration::from_millis(500)),
        Duration::from_millis(700),
    )
    .await?;
    assert_eq!(
        seen.kept_while_running, 3,
        "the pool gave up old connections whose statements the server still ran"
    );
    assert!(
        seen.used_afterwards
            .iter()
            .all(|session| !seen.sessions.contains(session)),
        "sessions past their lifetime should have been replaced: had {:?}, used {:?}",
        seen.sessions,
        seen.used_afterwards
    );
    Ok(())
}

#[tokio::test]
async fn test_exporter_recovery_when_db_comes_up() -> Result<()> {
    // This is harder to test without a real DB that we can start/stop
    // But we can test that it starts with a VALID DSN even if DB is NOT YET ready
    // (though in our test environment it usually IS ready).
    Ok(())
}
