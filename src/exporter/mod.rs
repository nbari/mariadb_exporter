use crate::{
    cli::telemetry::shutdown_tracer,
    collectors::{
        config::CollectorConfig,
        registry::CollectorRegistry,
        util::{
            get_excluded_databases, parse_mariadb_version, set_base_connect_options_from_dsn,
            set_mariadb_version,
        },
    },
};
use anyhow::{Context, Result, anyhow};
use axum::{
    Extension, Router,
    body::Body,
    http::{HeaderName, HeaderValue, Request},
    routing::get,
};
use secrecy::{ExposeSecret, SecretString};
use sqlx::{Connection as _, mysql::MySqlPoolOptions};
use std::time::Duration;
use tokio::net::TcpListener;
use tower::ServiceBuilder;
use tower_http::{
    request_id::PropagateRequestIdLayer, set_header::SetRequestHeaderLayer, trace::TraceLayer,
};
use tracing::{Span, debug, error, info, info_span, warn};
use ulid::Ulid;

const POOL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long startup waits for the server's version before it starts serving.
///
/// The pool's acquire timeout bounds getting a connection, not the query that follows. A
/// server that accepts the connection and then stops answering would otherwise keep the
/// HTTP listener from starting, and `/livez` and `/metrics` with it. Every scrape reads
/// the version again, so giving up here loses nothing.
const STARTUP_VERSION_TIMEOUT: Duration = Duration::from_secs(3);

/// How long past the scrape budget a connection may take to answer when the pool takes
/// it back; see [`answers_before_release`].
const RELEASE_GRACE: Duration = Duration::from_secs(1);

/// How long a session is used before the pool replaces it. It is replaced when it is
/// given back past this age, so it is used once more after it. One that sits idle is
/// closed after between one and two of these, as the pool looks once per period.
const CONNECTION_LIFETIME: Duration = Duration::from_mins(2);

mod handlers;
mod shutdown;
#[cfg(feature = "telemetry")]
mod telemetry;
mod tls_files;

pub mod built_info {
    #![allow(clippy::doc_markdown)]
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

/// The full hash of the commit this was built from, found by `build.rs`.
pub const GIT_COMMIT_HASH: Option<&str> = option_env!("MARIADB_EXPORTER_GIT_COMMIT");

/// Starts the `MariaDB` metrics exporter
///
/// # Errors
///
/// Returns an error if database connection, HTTP server setup, or shutdown handling fails
pub async fn new(
    port: u16,
    listen: Option<String>,
    dsn: SecretString,
    config: CollectorConfig,
) -> Result<()> {
    // Before the first connection: SQLx reads what the TLS parameters name then.
    tls_files::preflight(&dsn).await?;

    let pool = connect_pool(&dsn, config.scrape_timeout)?;

    match tokio::time::timeout(STARTUP_VERSION_TIMEOUT, initialize_version(&pool)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!(
            "Failed to initialize MariaDB version at startup: {}. Will retry during collection.",
            e
        ),
        Err(_) => warn!(
            "MariaDB did not report its version within {:?} at startup. Will retry during collection.",
            STARTUP_VERSION_TIMEOUT
        ),
    }

    let _ = set_base_connect_options_from_dsn(&dsn);

    let mut collectors: Vec<String> = config.enabled_collectors.iter().cloned().collect();
    collectors.sort();

    let registry = CollectorRegistry::new(&config);

    // After the base options are set: the task replaces them, and the pool's, when the
    // TLS files are renewed. It opens its connection while no scrape runs, and stops when
    // this function returns.
    let _tls_files = tls_files::watch_tls_files(&dsn, pool.clone(), registry.session_lock());

    let app = build_router(pool.clone(), registry);

    let (listener, bind_addr) = bind_listener(port, listen).await?;

    let excluded = get_excluded_databases();

    print_startup(&bind_addr, &collectors, excluded);

    run_server(listener, app).await;

    info!("shutting down");

    let closed = tokio::time::timeout(POOL_SHUTDOWN_TIMEOUT, pool.close())
        .await
        .with_context(|| {
            format!("closing MariaDB pool exceeded timeout of {POOL_SHUTDOWN_TIMEOUT:?}")
        });

    shutdown_tracer();

    closed
}

/// Builds the shared, lazily connected pool.
///
/// Every connection bounds its own statements on the server to `scrape_timeout`; see
/// [`apply_session_bounds`]. A connection that is given back is tested with a limit; see
/// [`answers_before_release`].
///
/// # Errors
///
/// Returns an error if the DSN cannot be parsed.
pub fn connect_pool(dsn: &SecretString, scrape_timeout: Duration) -> Result<sqlx::MySqlPool> {
    connect_pool_with_lifetime(dsn, scrape_timeout, CONNECTION_LIFETIME)
}

/// [`connect_pool`] with the lifetime of a session given, so that a test need not wait
/// two minutes for a connection to grow old.
///
/// # Errors
///
/// Returns an error if the DSN cannot be parsed.
#[doc(hidden)]
pub fn connect_pool_with_lifetime(
    dsn: &SecretString,
    scrape_timeout: Duration,
    lifetime: Duration,
) -> Result<sqlx::MySqlPool> {
    let db_dsn = dsn.expose_secret().to_string();
    let release_timeout = scrape_timeout.saturating_add(RELEASE_GRACE);

    let pool = MySqlPoolOptions::new()
        .min_connections(0)
        .max_connections(3)
        // Not the pool's `max_lifetime`: the pool applies that before it tests a
        // connection it takes back, so it closed an old connection whose statement the
        // server still ran, and opened a fourth session for the next query. An old
        // connection is retired below instead, once it has answered.
        .max_lifetime(None)
        .idle_timeout(lifetime)
        .acquire_timeout(Duration::from_secs(2))
        .test_before_acquire(true)
        .after_connect(move |conn, _meta| {
            Box::pin(async move {
                apply_session_bounds(conn, scrape_timeout).await;
                note_session(conn).await;
                Ok(())
            })
        })
        .after_release(move |conn, meta| {
            Box::pin(async move {
                let answered = answers_before_release(conn, release_timeout).await?;
                // `false` closes the connection with a goodbye; its slot is free for a
                // new session only after that.
                Ok(answered && meta.age < lifetime)
            })
        })
        .connect_lazy(&db_dsn)?;

    info!("Database pool initialized (lazy)");

    Ok(pool)
}

/// Tests a connection the pool is taking back, and gives up after `limit`.
///
/// The pool does this test itself, with a ping that has no limit, and keeps the
/// connection's slot until the ping returns. A connection that comes back because a query
/// on it was given up (a scrape aborted on `--scrape.timeout-ms`, a client that left) may
/// be on a server that no longer answers: that ping then held the slot until TCP gave up,
/// and three of them left `/metrics` without a connection for a server that was reachable
/// again. An error here makes the pool close the connection instead.
///
/// The limit is not short on purpose. A statement that is only slow runs on after its
/// client disconnects, and its session counts against the account's
/// `MAX_USER_CONNECTIONS` until it ends: closing such a connection at once and opening
/// another would exceed the three connections the documented account allows. The ping
/// first reads the answer of the statement that was given up, and the server stops that
/// statement after the scrape budget ([`apply_session_bounds`]), so a connection gets
/// that long, and [`RELEASE_GRACE`] on top, before it counts as silent.
///
/// When the server did stop the statement, that answer is an error, and the ping reports
/// it instead of sending its own packet. The connection is in step again at that point,
/// so it is asked once more and kept if it answers: the session stays and nothing has to
/// be opened in its place.
///
/// Two cases are not covered. A statement that was given up while its rows were arriving
/// does not come back: the driver reads a packet's header and body in two steps and
/// loses the header when it is interrupted between them, so nothing it reads afterwards
/// makes sense and the connection is closed on the limit. And the pool's own ping still
/// follows this one without a limit, so a server that stops answering between the two
/// keeps the slot as before.
async fn answers_before_release(
    conn: &mut sqlx::MySqlConnection,
    limit: Duration,
) -> Result<bool, sqlx::Error> {
    let answers = async {
        match conn.ping().await {
            Err(sqlx::Error::Database(error)) => {
                debug!(%error, "a statement that was given up ended with an error");
                conn.ping().await
            }
            answer => answer,
        }
    };
    match tokio::time::timeout(limit, answers).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer within {limit:?} when the connection was given back"),
        ))),
    }
}

/// Bounds every statement of this connection on the server side.
///
/// When a scrape exceeds `--scrape.timeout-ms` the exporter drops its futures, but the
/// server thread runs on until its statement finishes. One blocked on a
/// metadata lock, such as an `information_schema` read during an `ALTER TABLE` or
/// `FLUSH TABLES WITH READ LOCK`, would wait up to `lock_wait_timeout`, a day by default,
/// and repeated scrapes would pile such threads up towards `max_connections`. So
/// `max_statement_time` (`MariaDB`) and `lock_wait_timeout` are capped at the scrape budget.
///
/// The bound is per statement: a scrape runs several, so it limits how long any one of them
/// can hold a server thread, not the scrape as a whole. The server checks it at execution
/// checkpoints, so it is a best-effort limit.
///
/// Never fails the connection: a server, or a proxy in front of it, that refuses one of the
/// statements still serves metrics, just without that bound.
async fn apply_session_bounds(conn: &mut sqlx::MySqlConnection, scrape_timeout: Duration) {
    let statement_seconds = scrape_timeout.as_secs_f64();
    // `lock_wait_timeout` takes whole seconds, at least one.
    let lock_seconds = scrape_timeout.as_millis().div_ceil(1000).max(1);

    // Only ever tighten: a stricter limit the session inherited (from the global setting or
    // the account's `MAX_STATEMENT_TIME`) stays. `max_statement_time = 0` means unlimited.
    for (variable, value) in [
        (
            "max_statement_time",
            format!(
                "IF(@@session.max_statement_time > 0 AND @@session.max_statement_time < \
                 {statement_seconds:.3}, @@session.max_statement_time, {statement_seconds:.3})"
            ),
        ),
        (
            "lock_wait_timeout",
            format!("LEAST(@@session.lock_wait_timeout, {lock_seconds})"),
        ),
    ] {
        // The values are formatted numbers, never user text.
        let statement = format!("SET SESSION {variable} = {value}");
        if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(&mut *conn)
            .await
        {
            if matches!(
                crate::collectors::util::classify_query_error(&e),
                crate::collectors::util::QueryFailure::Absent
            ) {
                tracing::debug!(variable, error = %e, "server has no such variable; not bounding it");
            } else {
                warn!(variable, error = %e, "could not bound exporter queries on the server");
            }
        }
    }
}

/// Remembers the thread id of a session the pool opened, so that the `activity` collector
/// can leave the exporter's own sessions out of what it counts.
///
/// Never fails the connection: without the id the session is counted like any other.
async fn note_session(conn: &mut sqlx::MySqlConnection) {
    // Sent as text: one round trip, and no prepared statement left on the session.
    //
    // With the id goes the time the server started: thread ids begin again after a
    // restart, and the ids of the run before must not be taken for the exporter's. The
    // server's uptime is the time of the statement minus its start, so the difference is
    // that start, whatever either clock did in between.
    let session = match sqlx::raw_sql(
        "SELECT CAST(CONNECTION_ID() AS UNSIGNED),
                CAST(UNIX_TIMESTAMP() - VARIABLE_VALUE AS SIGNED)
         FROM information_schema.GLOBAL_STATUS
         WHERE VARIABLE_NAME = 'UPTIME'",
    )
    .fetch_one(&mut *conn)
    .await
    {
        Ok(row) => sqlx::Row::try_get::<u64, _>(&row, 0)
            .and_then(|thread_id| Ok((thread_id, sqlx::Row::try_get::<i64, _>(&row, 1)?))),
        Err(e) => Err(e),
    };
    match session {
        Ok((thread_id, server_started)) => {
            crate::collectors::util::note_own_session(thread_id, server_started);
        }
        Err(e) => debug!(error = %e, "could not read the session's thread id"),
    }
}

/// Reads the server's version once, before the first scrape.
///
/// The connection is taken out of the pool for the lookup. Startup gives up on a server
/// that stopped answering, and the pool pings a connection that was dropped in the middle
/// of a query before it reuses it: on a silent connection that ping never returns, and it
/// would keep one of the pool's three slots and make the pool's shutdown time out.
/// Dropping a detached connection closes its socket and nothing else.
async fn initialize_version(pool: &sqlx::MySqlPool) -> Result<()> {
    let mut conn = pool
        .acquire()
        .await
        .context("Failed to get MariaDB version")?
        .detach();
    let version_string = sqlx::query_scalar::<_, String>("SELECT VERSION()")
        .fetch_one(&mut conn)
        .await;
    if let Err(error) = conn.close().await {
        debug!(%error, "closing the startup connection failed");
    }
    let version_string = version_string.context("Failed to get MariaDB version")?;

    let version_num = parse_mariadb_version(&version_string);

    set_mariadb_version(version_num);
    info!(version = version_num, "MariaDB version detected");
    Ok(())
}

/// Builds the HTTP router without binding a socket.
///
/// The server path calls this with the shared pool and registry; integration tests call it
/// directly to drive the handlers in-process — e.g. proving `/health` never goes through
/// the registry's single-flight scrape gate while a scrape holds it.
pub fn build_router(pool: sqlx::MySqlPool, registry: CollectorRegistry) -> Router {
    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(make_span)
        .on_response(on_response);

    let middleware = ServiceBuilder::new()
        .layer(SetRequestHeaderLayer::if_not_present(
            HeaderName::from_static("x-request-id"),
            |_req: &_| HeaderValue::from_str(Ulid::generate().to_string().as_str()).ok(),
        ))
        .layer(PropagateRequestIdLayer::new(HeaderName::from_static(
            "x-request-id",
        )))
        .layer(trace_layer);
    #[cfg(feature = "telemetry")]
    let middleware = middleware.layer(axum::middleware::from_fn(telemetry::add_trace_headers));

    Router::new()
        .route("/metrics", get(handlers::metrics))
        .route("/health", get(handlers::health).options(handlers::health))
        .route("/livez", get(handlers::live).options(handlers::live))
        .layer(middleware.layer(Extension(pool)).layer(Extension(registry)))
}

async fn bind_listener(port: u16, listen: Option<String>) -> Result<(TcpListener, String)> {
    if let Some(addr) = listen {
        let ip = addr.parse::<std::net::IpAddr>().map_err(|_| {
            anyhow!(
                "Invalid IP address: '{addr}'. Expected IPv4 (e.g., 0.0.0.0, 127.0.0.1) or IPv6 (e.g., ::, ::1)"
            )
        })?;
        let bind_addr = format!("{ip}:{port}");
        let listener = TcpListener::bind(&bind_addr)
            .await
            .with_context(|| format!("Failed to bind to {bind_addr}"))?;
        let display = if ip.is_ipv6() {
            format!("[{ip}]:{port}")
        } else {
            bind_addr.clone()
        };
        Ok((listener, display))
    } else {
        if let Ok(listener) = TcpListener::bind(format!("::0:{port}")).await {
            return Ok((listener, format!("[::]:{port}")));
        }
        let listener = TcpListener::bind(format!("0.0.0.0:{port}")).await?;
        Ok((listener, format!("0.0.0.0:{port}")))
    }
}

fn print_startup(bind_addr: &str, collectors: &[String], excluded: &[String]) {
    println!(
        "{} {} - Listening on {bind_addr}\n\nEnabled collectors:\n{}",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        format_list(collectors),
    );

    if !excluded.is_empty() {
        println!("\nExcluded databases:\n{}", format_list(excluded));
    }
}

async fn run_server(listener: TcpListener, app: Router) {
    if let Err(e) = axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown::shutdown_signal_handler())
        .await
    {
        error!(error=%e, "server error");
    }
}

// Helper to format a list of items with a leading dash and indentation for the
// start up message
fn format_list<T: std::fmt::Display>(items: &[T]) -> String {
    items
        .iter()
        .map(|i| format!("  - {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn make_span(request: &Request<Body>) -> Span {
    let method = request.method().as_str();

    let path = request.uri().path();

    let target = request.uri().to_string();

    let scheme = request.uri().scheme_str().unwrap_or("http");

    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("none");

    let user_agent = request
        .headers()
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    let span = info_span!(
        "http.server.request",
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        http.method = method,
        http.route = path,
        http.target = target,
        http.scheme = scheme,
        http.user_agent = user_agent,
        request_id = request_id,
    );

    #[cfg(feature = "telemetry")]
    telemetry::set_parent(request, &span);

    span
}

fn on_response<B>(response: &axum::http::Response<B>, latency: Duration, span: &Span) {
    if response.status().is_server_error() {
        span.record("otel.status_code", "ERROR");
    } else {
        span.record("otel.status_code", "OK");
    }

    #[allow(clippy::cast_possible_truncation)]
    let elapsed_ms = latency.as_millis() as u64;

    #[cfg(feature = "telemetry")]
    if let Some(trace_id) = telemetry::trace_id(span) {
        info!(
            parent: span,
            status = response.status().as_u16(),
            elapsed_ms,
            trace_id = %trace_id,
            "request completed"
        );
        return;
    }
    info!(
        parent: span,
        status = response.status().as_u16(),
        elapsed_ms,
        "request completed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_records_status_on_request_span() -> Result<()> {
        use crate::trace_capture;
        use anyhow::{Context as _, ensure};

        let (subscriber, observations) = trace_capture::subscriber();
        tracing::subscriber::with_default(subscriber, || -> Result<()> {
            for (status, expected) in [(200, "OK"), (400, "OK"), (500, "ERROR"), (503, "ERROR")] {
                let request = Request::builder()
                    .uri("/metrics")
                    .header("x-request-id", "status-probe")
                    .body(Body::empty())?;
                let span = make_span(&request);
                let id = span.id().context("request span disabled")?;
                let response = axum::http::Response::builder().status(status).body(())?;
                on_response(&response, Duration::from_millis(1), &span);
                let event = observations
                    .try_iter()
                    .find(|event| {
                        event
                            .fields
                            .get("message")
                            .is_some_and(|message| message == "request completed")
                    })
                    .context("completion log missing")?;
                trace_capture::assert_request(&event, &id, "status-probe")?;
                ensure!(
                    event
                        .scope
                        .first()
                        .and_then(|root| root.fields.get("otel.status_code"))
                        .map(String::as_str)
                        == Some(expected),
                    "status {status} was not recorded: {event:?}"
                );
            }
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_git_commit_hash_is_valid_if_present() {
        // GIT_COMMIT_HASH is an Option - either Some(hash) or None
        if let Some(hash) = GIT_COMMIT_HASH {
            // If present, should be a valid git hash (hex string)
            assert!(
                hash.len() >= 7,
                "Git commit hash should be at least 7 chars, got: {hash}"
            );
            assert!(
                hash.chars().all(|c| c.is_ascii_hexdigit()),
                "Git commit hash should be hex digits, got: {hash}"
            );
        } else {
            // None is valid when built from a source tarball without git information
            println!("No git commit hash available (normal for a source tarball)");
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_format_list_empty() {
        let items: Vec<String> = vec![];
        let result = format_list(&items);
        assert_eq!(result, "");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_format_list_single_item() {
        let items = vec!["item1"];
        let result = format_list(&items);
        assert_eq!(result, "  - item1");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_format_list_multiple_items() {
        let items = vec!["item1", "item2", "item3"];
        let result = format_list(&items);
        assert_eq!(result, "  - item1\n  - item2\n  - item3");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_format_list_with_numbers() {
        let items = vec![1, 2, 3];
        let result = format_list(&items);
        assert_eq!(result, "  - 1\n  - 2\n  - 3");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_format_list_formatting() {
        let items = vec!["collector1", "collector2"];
        let result = format_list(&items);

        // Should start with two spaces and a dash
        assert!(result.starts_with("  - "));

        // Should contain both items
        assert!(result.contains("collector1"));
        assert!(result.contains("collector2"));

        // Should have newline between items
        assert!(result.contains('\n'));
    }

    // Test the on_response function behavior
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_on_response_status_codes() {
        use axum::http::{Response, StatusCode};
        use std::time::Duration;
        use tracing::info_span;

        let span = info_span!("test");

        // Test with 200 OK
        let response_ok = Response::builder().status(StatusCode::OK).body(()).unwrap();

        let latency = Duration::from_millis(100);

        // This should not panic
        on_response(&response_ok, latency, &span);

        // Test with 500 error
        let response_err = Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(())
            .unwrap();

        on_response(&response_err, latency, &span);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_make_span_creates_span() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder()
            .method("GET")
            .uri("/metrics")
            .header("user-agent", "test-client")
            .body(Body::empty())
            .unwrap();

        let span = make_span(&request);

        // Verify span was created with correct metadata
        assert_eq!(
            span.metadata().map(tracing::Metadata::name),
            Some("http.server.request")
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_make_span_with_request_id() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder()
            .method("POST")
            .uri("/health")
            .header("x-request-id", "test-id-12345")
            .header("user-agent", "Mozilla/5.0")
            .body(Body::empty())
            .unwrap();

        let span = make_span(&request);

        // Just verify it doesn't panic and the span has the correct name
        assert_eq!(
            span.metadata().map(tracing::Metadata::name),
            Some("http.server.request")
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_make_span_without_optional_headers() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder()
            .method("GET")
            .uri("/")
            .body(Body::empty())
            .unwrap();

        let span = make_span(&request);

        // Should still create a valid span even without optional headers
        assert_eq!(
            span.metadata().map(tracing::Metadata::name),
            Some("http.server.request")
        );
    }
}
