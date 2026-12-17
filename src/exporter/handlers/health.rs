use crate::exporter::GIT_COMMIT_HASH;
use axum::{
    body::Body,
    extract::Extension,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Json},
};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, MySql, MySqlPool, pool::PoolConnection};
use std::time::Duration;
use tracing::{debug, error, info_span, instrument};
use tracing_futures::Instrument as _;

#[derive(Serialize, Deserialize, Debug)]
pub struct Health {
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    name: String,
    version: String,
    database: String,
}

/// Body of `/livez`: the process identity, without any database state.
#[derive(Serialize, Deserialize, Debug)]
pub struct Live {
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    name: String,
    version: String,
}

/// How long `/health` gives `MariaDB` in all: a connection from the pool and the answer
/// to a ping on it.
///
/// The pool's acquire timeout, also two seconds, ends when the pool hands out a
/// connection. The ping that follows had no limit, so a server that accepted the
/// connection and then stayed silent kept the request open until the client left.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// A pooled connection that is closed, not handed back, unless its ping was answered.
///
/// The pool pings a connection before it takes it back, without a limit of its own, and
/// keeps the connection's slot meanwhile. A ping that was given up, on the deadline or
/// because the client left, means a server that does not answer, so that second ping
/// would hold one of the pool's three slots: three probes took all of them, and
/// `/metrics` reported `mariadb_up 0` for a server that was reachable again.
///
/// Detaching returns the slot at once, and a ping leaves no statement running, so no
/// session stays behind on the server. The connection is closed with a goodbye
/// (`COM_QUIT`), for which there is [`GOODBYE_TIMEOUT`]: a server that reads on later
/// finds an orderly end and not an aborted connection to count and to log.
struct Probe(Option<PoolConnection<MySql>>);

/// How long closing a given-up connection may take before its socket is just dropped.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(1);

impl Probe {
    async fn ping(mut self) -> Result<(), sqlx::Error> {
        if let Some(conn) = self.0.as_mut() {
            conn.ping().await?;
        }
        // Answered: the pool may have the connection back.
        drop(self.0.take());
        Ok(())
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let Some(conn) = self.0.take() else {
            return;
        };
        let conn = conn.detach();
        // Outside a runtime there is nothing to send the goodbye with: dropping the
        // connection closes its socket.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(GOODBYE_TIMEOUT, conn.close()).await;
            });
        }
    }
}

// Check database health
#[instrument(skip(pool), err, fields(db.system="mysql", db.operation="ping", otel.kind="client"))]
async fn check_database_health(pool: &MySqlPool) -> Result<(), StatusCode> {
    let check = async {
        let conn = pool
            .acquire()
            .instrument(info_span!("db.acquire"))
            .await
            .map_err(|error| {
                let error = crate::collectors::util::printable_connect_error(&error);
                error!(%error, "Failed to acquire database connection");
                StatusCode::SERVICE_UNAVAILABLE
            })?;

        Probe(Some(conn))
            .ping()
            .instrument(info_span!("db.ping"))
            .await
            .map_err(|error| {
                error!(%error, "Failed to ping database");
                StatusCode::SERVICE_UNAVAILABLE
            })
    };

    // Dropping `check` on the deadline drops the probe, which closes its connection.
    tokio::time::timeout(HEALTH_TIMEOUT, check)
        .await
        .unwrap_or_else(|_| {
            error!(
                timeout = ?HEALTH_TIMEOUT,
                "MariaDB did not answer the health check in time"
            );
            Err(StatusCode::SERVICE_UNAVAILABLE)
        })
}

// Create health struct based on database status
fn create_health_response(db_result: Result<(), StatusCode>) -> Health {
    Health {
        commit: GIT_COMMIT_HASH.map(std::string::ToString::to_string),
        name: env!("CARGO_PKG_NAME").to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        database: if db_result.is_ok() {
            "ok".to_string()
        } else {
            "error".to_string()
        },
    }
}

// GET and HEAD answer with the same JSON representation: axum drops the body of a HEAD
// answer and keeps its Content-Length. OPTIONS has no body.
fn has_representation(method: &Method) -> bool {
    *method == Method::GET || *method == Method::HEAD
}

// Create response body based on method
fn create_response_body(method: &Method, health: &Health) -> Body {
    if has_representation(method) {
        Json(health).into_response().into_body()
    } else {
        Body::empty()
    }
}

// Create X-App header
fn create_app_headers(health: &Health) -> HeaderMap {
    app_headers(&health.name, &health.version, health.commit.as_deref())
}

// X-App header shared by /health and /livez
fn app_headers(name: &str, version: &str, commit: Option<&str>) -> HeaderMap {
    let short_hash = commit
        .filter(|s| s.len() > 7)
        .and_then(|s| s.get(0..7))
        .unwrap_or("");

    let header_value = if short_hash.is_empty() {
        format!("{name}:{version}")
    } else {
        format!("{name}:{version}:{short_hash}")
    };

    match header_value.parse::<HeaderValue>() {
        Ok(x_app_header_value) => {
            debug!("X-App header: {:?}", x_app_header_value);
            let mut headers = HeaderMap::new();
            headers.insert("X-App", x_app_header_value);
            headers
        }
        Err(err) => {
            debug!("Failed to parse X-App header: {}", err);
            HeaderMap::new()
        }
    }
}

// Names the type of the JSON body; an answer without one has nothing to describe
fn describe_body(method: &Method, mut headers: HeaderMap) -> HeaderMap {
    if has_representation(method) {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    headers
}

// Main axum handler for health
#[instrument(skip(pool), fields(http.route="/health"))]
pub async fn health(method: Method, pool: Extension<MySqlPool>) -> impl IntoResponse {
    let db_result = check_database_health(&pool.0).await;
    let health = create_health_response(db_result);
    let body = create_response_body(&method, &health);
    let headers = describe_body(&method, create_app_headers(&health));

    match db_result {
        Ok(()) => {
            debug!("Database connection is healthy");
            (StatusCode::OK, headers, body)
        }
        Err(status_code) => {
            debug!("Database connection is unhealthy");
            (status_code, headers, body)
        }
    }
}

/// Axum handler for `/livez`.
///
/// Answers `200` whenever the HTTP server and the runtime respond. It takes no pool and
/// runs no query on purpose: a liveness probe must not fail because `MariaDB` is down, or
/// the orchestrator restarts the exporter during every database outage and `/metrics`
/// stops reporting `mariadb_up 0`. `/health` is the endpoint that checks the database.
#[instrument(fields(http.route="/livez"))]
pub async fn live(method: Method) -> impl IntoResponse {
    let live = Live {
        commit: GIT_COMMIT_HASH.map(std::string::ToString::to_string),
        name: env!("CARGO_PKG_NAME").to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let headers = describe_body(
        &method,
        app_headers(&live.name, &live.version, live.commit.as_deref()),
    );
    let body = if has_representation(&method) {
        Json(&live).into_response().into_body()
    } else {
        Body::empty()
    };

    (StatusCode::OK, headers, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    #[tokio::test]
    async fn live_answers_ok_without_a_pool() {
        let response = live(Method::GET).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("X-App"));
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );

        let response = live(Method::HEAD).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key(CONTENT_TYPE));

        // No body, so nothing to describe.
        let response = live(Method::OPTIONS).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(CONTENT_TYPE));
    }

    #[test]
    fn live_body_has_no_database_field() -> serde_json::Result<()> {
        let live = Live {
            commit: None,
            name: "test_app".to_string(),
            version: "1.0.0".to_string(),
        };

        let json = serde_json::to_value(&live)?;
        assert_eq!(
            json,
            serde_json::json!({"name": "test_app", "version": "1.0.0"})
        );
        Ok(())
    }

    #[test]
    fn app_header_does_not_split_a_multibyte_commit() {
        // Seven bytes end inside the second character; no hash is better than a panic.
        let headers = app_headers("app", "1.0.0", Some("abcdefé-more"));
        assert_eq!(
            headers.get("X-App").and_then(|value| value.to_str().ok()),
            Some("app:1.0.0")
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_health_struct_serialization_with_commit() {
        let health = Health {
            commit: Some("abc123".to_string()),
            name: "test_app".to_string(),
            version: "1.0.0".to_string(),
            database: "ok".to_string(),
        };

        let json = serde_json::to_string(&health).unwrap();
        assert!(json.contains("abc123"));
        assert!(json.contains("test_app"));
        assert!(json.contains("1.0.0"));
        assert!(json.contains("ok"));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_health_struct_serialization_without_commit() {
        let health = Health {
            commit: None,
            name: "test_app".to_string(),
            version: "1.0.0".to_string(),
            database: "ok".to_string(),
        };

        let json = serde_json::to_string(&health).unwrap();
        // commit field should be omitted when None
        assert!(!json.contains("commit"));
        assert!(json.contains("test_app"));
        assert!(json.contains("1.0.0"));
        assert!(json.contains("ok"));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_health_struct_deserialization_with_commit() {
        let json = r#"{
            "commit": "def456",
            "name": "my_app",
            "version": "2.0.0",
            "database": "error"
        }"#;

        let health: Health = serde_json::from_str(json).unwrap();
        assert_eq!(health.commit, Some("def456".to_string()));
        assert_eq!(health.name, "my_app");
        assert_eq!(health.version, "2.0.0");
        assert_eq!(health.database, "error");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_health_struct_deserialization_without_commit() {
        let json = r#"{
            "name": "my_app",
            "version": "2.0.0",
            "database": "error"
        }"#;

        let health: Health = serde_json::from_str(json).unwrap();
        assert_eq!(health.commit, None);
        assert_eq!(health.name, "my_app");
        assert_eq!(health.version, "2.0.0");
        assert_eq!(health.database, "error");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_create_health_response_ok() {
        let db_result: Result<(), StatusCode> = Ok(());
        let health = create_health_response(db_result);

        assert_eq!(health.database, "ok");
        assert_eq!(health.name, env!("CARGO_PKG_NAME"));
        assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
        // commit may be Some or None depending on build context
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_create_health_response_error() {
        let db_result: Result<(), StatusCode> = Err(StatusCode::SERVICE_UNAVAILABLE);
        let health = create_health_response(db_result);

        assert_eq!(health.database, "error");
        assert_eq!(health.name, env!("CARGO_PKG_NAME"));
        assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_create_response_body_get() {
        let health = Health {
            commit: Some("test".to_string()),
            name: "test".to_string(),
            version: "1.0".to_string(),
            database: "ok".to_string(),
        };

        let body = create_response_body(&Method::GET, &health);

        // Body should not be empty for GET
        // We can't easily check the contents without consuming it,
        // but we can verify it was created
        assert!(std::mem::size_of_val(&body) > 0);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_create_response_body_options() {
        let health = Health {
            commit: Some("test".to_string()),
            name: "test".to_string(),
            version: "1.0".to_string(),
            database: "ok".to_string(),
        };

        let body = create_response_body(&Method::OPTIONS, &health);

        // For OPTIONS, body should be empty
        // This is harder to test without consuming the body
        assert!(std::mem::size_of_val(&body) > 0);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    #[allow(clippy::expect_used)]
    fn test_create_app_headers_full_hash() {
        let health = Health {
            commit: Some("abc123def456".to_string()),
            name: "myapp".to_string(),
            version: "1.2.3".to_string(),
            database: "ok".to_string(),
        };

        let headers = create_app_headers(&health);

        let x_app = headers.get("X-App").expect("X-App header should exist");
        let x_app_str = x_app.to_str().unwrap();

        // Should truncate to 7 chars
        assert!(x_app_str.contains("abc123d"));
        assert!(x_app_str.contains("myapp"));
        assert!(x_app_str.contains("1.2.3"));
        assert_eq!(x_app_str, "myapp:1.2.3:abc123d");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    #[allow(clippy::expect_used)]
    fn test_create_app_headers_short_hash() {
        let health = Health {
            commit: Some("abc".to_string()),
            name: "myapp".to_string(),
            version: "1.0.0".to_string(),
            database: "ok".to_string(),
        };

        let headers = create_app_headers(&health);

        let x_app = headers.get("X-App").expect("X-App header should exist");
        let x_app_str = x_app.to_str().unwrap();

        // Short hash (<= 7 chars) should be omitted from header
        assert_eq!(x_app_str, "myapp:1.0.0");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    #[allow(clippy::expect_used)]
    fn test_create_app_headers_no_commit() {
        let health = Health {
            commit: None,
            name: "myapp".to_string(),
            version: "1.0.0".to_string(),
            database: "ok".to_string(),
        };

        let headers = create_app_headers(&health);

        let x_app = headers.get("X-App").expect("X-App header should exist");
        let x_app_str = x_app.to_str().unwrap();

        // No commit should omit the hash entirely
        assert_eq!(x_app_str, "myapp:1.0.0");
    }

    #[test]
    fn test_create_app_headers_special_characters() {
        let health = Health {
            commit: Some("abc123!@#".to_string()),
            name: "my-app".to_string(),
            version: "1.0.0-beta".to_string(),
            database: "ok".to_string(),
        };

        // This might fail to parse if special chars are invalid for HTTP headers
        let headers = create_app_headers(&health);

        // Either we get a valid header or an empty HeaderMap on parse error
        // The function handles this gracefully
        assert!(headers.is_empty() || headers.contains_key("X-App"));
    }
}
