//! Shared utilities for collectors:
//! - Global, read-only exclusion list of databases (set once at startup).
//! - Parsed base connection options derived from the DSN to build per-database connections.
//! - Ephemeral per-database connections (opened per query, closed on drop — never cached).

use anyhow::{Result, anyhow};
use arc_swap::ArcSwap;
use once_cell::sync::OnceCell;
use regex::Regex;
use secrecy::{ExposeSecret, SecretString};
use sqlx::Connection;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::{str::FromStr, sync::Arc};
use tracing::{debug, warn};
use url::Url;

/// Global holder for excluded databases, set once at startup via CLI/env.
static EXCLUDED: OnceCell<Arc<[String]>> = OnceCell::new();

/// The base connect options parsed from the DSN, and the DSN's default database.
///
/// One value, set once: a reader finds both or neither, and of two callers that arrive
/// together with different DSNs one sets both. As two cells, one caller could set the
/// default database and the other the options, and `open_db_connection` then compared
/// against the wrong database.
///
/// The options can be replaced, the database cannot: renewed TLS files come with the same
/// DSN; see [`replace_base_connect_options`].
static BASE: OnceCell<(ArcSwap<MySqlConnectOptions>, String)> = OnceCell::new();

/// `MariaDB` version number (e.g., `100_400` for v10.4).
static MARIADB_VERSION: OnceCell<ArcSwap<i32>> = OnceCell::new();

/// The sessions the exporter's pool opened, on the server run they were opened in.
#[derive(Debug)]
struct OwnSessions {
    /// When the server started, on its own clock, as the newest session read it.
    server_started: Option<i64>,
    /// Thread ids, newest last.
    thread_ids: VecDeque<u64>,
}

static OWN_SESSIONS: Mutex<OwnSessions> = Mutex::new(OwnSessions {
    server_started: None,
    thread_ids: VecDeque::new(),
});

/// How many of the exporter's own thread ids are remembered.
///
/// The pool holds three sessions. A session it gave up can run on for the scrape budget,
/// and a pool that is replacing its sessions opens three more, so a handful would do; the
/// rest is margin. The list has to be bounded because nothing tells when a session ended.
pub const OWN_SESSIONS_KEPT: usize = 16;

/// Conversion factor: Picoseconds to Seconds
pub const PICO_TO_SECONDS: f64 = 1_000_000_000_000.0;

/// How a failed query should be settled by the calling collector.
///
/// See [`classify_query_error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryFailure {
    /// The table, plugin, schema, column or system variable does not exist here, or the
    /// feature is switched off so the source has nothing to report. The data is known to be
    /// unavailable rather than merely unread, so the collector reports
    /// `Collected::Skipped` and its previous series are removed.
    Absent,
    /// The account may not read it. Worth warning about **once** — it is a configuration
    /// problem, not a version difference — but it is still a known unavailability, so the
    /// collector skips rather than publishing a fabricated zero.
    Denied,
    /// Anything else: a genuine or transient fault (lost connection, timeout, deadlock,
    /// malformed data, unexpected SQL error). It must propagate so the previous snapshot is
    /// preserved rather than cleared.
    Fault,
}

/// `ER_DBACCESS_DENIED_ERROR`: no access to the database.
pub const ER_DBACCESS_DENIED_ERROR: u16 = 1044;
/// `ER_BAD_DB_ERROR`: unknown database (for example `performance_schema` compiled out).
pub const ER_BAD_DB_ERROR: u16 = 1049;
/// `ER_BAD_FIELD_ERROR`: unknown column — the table exists but this build lacks the field.
pub const ER_BAD_FIELD_ERROR: u16 = 1054;
/// `ER_UNKNOWN_TABLE`: unknown table, raised by `information_schema` for absent plugin tables.
pub const ER_UNKNOWN_TABLE: u16 = 1109;
/// `ER_TABLEACCESS_DENIED_ERROR`: the account lacks `SELECT` on the table.
pub const ER_TABLEACCESS_DENIED_ERROR: u16 = 1142;
/// `ER_COLUMNACCESS_DENIED_ERROR`: the account lacks access to a column.
pub const ER_COLUMNACCESS_DENIED_ERROR: u16 = 1143;
/// `ER_NO_SUCH_TABLE`: the table does not exist (absent `performance_schema` table).
pub const ER_NO_SUCH_TABLE: u16 = 1146;
/// `ER_UNKNOWN_SYSTEM_VARIABLE`: `SELECT @@some_var` where the variable does not exist.
pub const ER_UNKNOWN_SYSTEM_VARIABLE: u16 = 1193;
/// `ER_SPECIFIC_ACCESS_DENIED_ERROR`: a required privilege such as `PROCESS`,
/// `BINLOG MONITOR`, `REPLICA MONITOR` or `SUPER` is missing. Raised by
/// `SHOW ENGINE INNODB STATUS`, `SHOW BINARY LOGS` and `SHOW REPLICA STATUS`.
pub const ER_SPECIFIC_ACCESS_DENIED_ERROR: u16 = 1227;
/// `ER_NOT_SUPPORTED_YET`: the statement is not supported by this server.
pub const ER_NOT_SUPPORTED_YET: u16 = 1235;
/// `ER_UNKNOWN_STORAGE_ENGINE`: `SHOW ENGINE <x> STATUS` for an engine that is not built in.
pub const ER_UNKNOWN_STORAGE_ENGINE: u16 = 1286;
/// `ER_PROCACCESS_DENIED_ERROR`: the account lacks access to a stored routine.
pub const ER_PROCACCESS_DENIED_ERROR: u16 = 1370;
/// `ER_NO_BINARY_LOGGING`: "You are not using binary logging" — the feature is switched off,
/// so there is no binlog to describe.
pub const ER_NO_BINARY_LOGGING: u16 = 1381;
/// `ER_PARSE_ERROR`: the server does not understand the statement.
///
/// Deliberately **not** classified as [`QueryFailure::Absent`] — a parse error normally means
/// the exporter emitted broken SQL, which is a fault. It is exported so the one place that
/// probes several spellings of the same statement (`SHOW ALL SLAVES STATUS` and friends) can
/// treat it as "this server does not know this form" without weakening the classifier for
/// everyone else.
pub const ER_PARSE_ERROR: u16 = 1064;

/// Returns the MariaDB/MySQL error number of a failed query, if it is a database error.
#[must_use]
pub fn mysql_error_number(error: &sqlx::Error) -> Option<u16> {
    error
        .as_database_error()?
        .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .map(sqlx::mysql::MySqlDatabaseError::number)
}

/// Classifies a failed query so a collector can tell "not available here" from "broke".
///
/// Deliberately keyed on the `MariaDB` **error number** rather than the error message:
/// matching a table name in the message text reads a permission error as an absent table,
/// because the name appears in both. `SQLSTATE` alone is not enough either — `MariaDB` reuses
/// `42000` for both `ER_TABLEACCESS_DENIED_ERROR` and a plain syntax error, and reports
/// `ER_UNKNOWN_SYSTEM_VARIABLE` and `ER_NO_BINARY_LOGGING` under the catch-all `HY000`.
///
/// `ER_ACCESS_DENIED_ERROR` (1045) is intentionally **not** treated as `Denied`: it is a
/// connection-time authentication failure, not a per-source privilege problem, and turning
/// it into a skip would silently erase every collector's metrics when credentials break.
///
/// Non-database `sqlx` errors (I/O, pool timeout, TLS, protocol, decode) are always
/// [`QueryFailure::Fault`].
#[must_use]
pub fn classify_query_error(error: &sqlx::Error) -> QueryFailure {
    let Some(number) = mysql_error_number(error) else {
        return QueryFailure::Fault;
    };

    match number {
        ER_BAD_DB_ERROR
        | ER_BAD_FIELD_ERROR
        | ER_UNKNOWN_TABLE
        | ER_NO_SUCH_TABLE
        | ER_UNKNOWN_SYSTEM_VARIABLE
        | ER_NOT_SUPPORTED_YET
        | ER_UNKNOWN_STORAGE_ENGINE
        | ER_NO_BINARY_LOGGING => QueryFailure::Absent,
        ER_DBACCESS_DENIED_ERROR
        | ER_TABLEACCESS_DENIED_ERROR
        | ER_COLUMNACCESS_DENIED_ERROR
        | ER_SPECIFIC_ACCESS_DENIED_ERROR
        | ER_PROCACCESS_DENIED_ERROR => QueryFailure::Denied,
        _ => QueryFailure::Fault,
    }
}

/// A once-per-process warning latch for an optional source the account may not read.
///
/// A revoked privilege is a configuration problem worth surfacing, but it does not heal on
/// its own, so warning on every scrape would turn a static misconfiguration into log noise.
/// The latch is shared across clones so a collector cloned into `CollectorType` does not
/// reset it.
#[derive(Debug, Clone, Default)]
pub struct DeniedOnce(Arc<AtomicBool>);

/// Gates a collector on `performance_schema` collecting data.
///
/// With `performance_schema` off — `MariaDB`'s default — its tables still exist but stay
/// empty, so `COUNT(*)` and `SUM(..)` read `0` and would be published as if they were
/// measurements. Returns `Some(Collected::Skipped)` when it is off, missing or unreadable,
/// so the caller removes its series instead; `None` when the caller should go on.
///
/// # Errors
///
/// Returns an error when the check itself fails for a reason other than the variable
/// being absent or unreadable.
pub async fn performance_schema_gate(
    pool: &sqlx::MySqlPool,
    denied: &DeniedOnce,
) -> Result<Option<crate::collectors::Collected>> {
    match sqlx::query_scalar::<_, i64>("SELECT @@performance_schema")
        .fetch_one(pool)
        .await
    {
        Ok(0) => {
            debug!("performance_schema is off; skipping");
            Ok(Some(crate::collectors::Collected::Skipped))
        }
        Ok(_) => Ok(None),
        Err(e) => match classify_query_error(&e) {
            QueryFailure::Absent => {
                debug!(error = %e, "@@performance_schema unavailable; skipping");
                Ok(Some(crate::collectors::Collected::Skipped))
            }
            QueryFailure::Denied => {
                denied.report("@@performance_schema", &e);
                Ok(Some(crate::collectors::Collected::Skipped))
            }
            QueryFailure::Fault => Err(e.into()),
        },
    }
}

/// Gates a collector on one `performance_schema` source actually collecting.
///
/// `performance_schema` can be on while the source is not: a disabled consumer stops the
/// tables from being updated (their values freeze), and a disabled instrument records
/// nothing (`wait/lock/metadata/sql/mdl` is off by default, so `metadata_locks` stays
/// empty). Every named consumer and instrument must exist and be enabled; otherwise this
/// returns `Some(Collected::Skipped)` like [`performance_schema_gate`].
///
/// # Errors
///
/// Returns an error when a check fails for a reason other than the source being absent or
/// unreadable.
pub async fn performance_schema_source_gate(
    pool: &sqlx::MySqlPool,
    denied: &DeniedOnce,
    consumers: &[&str],
    instruments: &[&str],
) -> Result<Option<crate::collectors::Collected>> {
    if let Some(skipped) = performance_schema_gate(pool, denied).await? {
        return Ok(Some(skipped));
    }

    for (table, names) in [
        ("setup_consumers", consumers),
        ("setup_instruments", instruments),
    ] {
        if names.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; names.len()].join(",");
        // Only the table name and the placeholders are formatted; the names are bound.
        let query = format!(
            "SELECT COUNT(*) FROM performance_schema.{table} \
             WHERE NAME IN ({placeholders}) AND ENABLED = 'YES'"
        );
        let mut statement = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query));
        for name in names {
            statement = statement.bind(*name);
        }
        match statement.fetch_one(pool).await {
            Ok(enabled) if usize::try_from(enabled).is_ok_and(|n| n == names.len()) => {}
            Ok(_) => {
                debug!(
                    ?names,
                    table, "performance_schema source is disabled; skipping"
                );
                return Ok(Some(crate::collectors::Collected::Skipped));
            }
            Err(e) => match classify_query_error(&e) {
                QueryFailure::Absent => {
                    debug!(error = %e, table, "performance_schema setup table unavailable; skipping");
                    return Ok(Some(crate::collectors::Collected::Skipped));
                }
                QueryFailure::Denied => {
                    denied.report("performance_schema setup tables", &e);
                    return Ok(Some(crate::collectors::Collected::Skipped));
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        }
    }
    Ok(None)
}

impl DeniedOnce {
    /// Report a denied optional source: `warn!` the first time, `debug!` afterwards.
    pub fn report(&self, source: &str, error: &sqlx::Error) {
        if self.0.swap(true, Ordering::Relaxed) {
            debug!(source, error = %error, "optional source still not readable; skipping");
        } else {
            warn!(
                source,
                error = %error,
                "permission denied reading optional source; its metrics will be absent until the privilege is granted"
            );
        }
    }
}

/// Conversion factor: Picoseconds to Milliseconds
pub const PICO_TO_MILLIS: f64 = 1_000_000_000.0;

/// List of internal/system schemas to exclude from general collection
pub const SYSTEM_SCHEMAS: &[&str] = &["mysql", "information_schema", "performance_schema", "sys"];

/// Set the excluded databases from CLI/env. Call this once during startup.
pub fn set_excluded_databases(list: Vec<String>) {
    let mut cleaned: Vec<String> = list
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    cleaned.dedup();
    let _ = EXCLUDED.set(Arc::from(cleaned));
}

/// Get the excluded databases as a static slice.
#[inline]
pub fn get_excluded_databases() -> &'static [String] {
    match EXCLUDED.get() {
        Some(arc) => &arc[..],
        None => &[],
    }
}

/// `?` placeholders, one per excluded database, for a `NOT IN (..)` list whose values are
/// then bound with [`get_excluded_databases`]. Empty when nothing is excluded, so callers
/// omit the clause entirely: `NOT IN ()` is a syntax error.
#[must_use]
pub fn excluded_databases_placeholders() -> String {
    vec!["?"; get_excluded_databases().len()].join(",")
}

/// Convenience check: is a given database name excluded?
#[inline]
#[must_use]
pub fn is_database_excluded(datname: &str) -> bool {
    get_excluded_databases().iter().any(|d| d == datname)
}

/// Remember the thread id of a session the exporter opened, so that a collector describing
/// the server's sessions can leave the exporter's own out. Only the newest
/// [`OWN_SESSIONS_KEPT`] are kept.
///
/// `server_started` is when the session's server started, in seconds on the server's
/// clock. A server gives out its thread ids from the beginning again after a restart
/// (measured: 5 to 10 before one, 4, 5, 6 after it), so the ids of the run before then
/// name other clients' sessions, and those would be missing from every count for as long
/// as they stay connected. A session of a server that started at another time therefore
/// empties the list first. Within one run an id is not given out twice, so the id of a
/// session that has ended names nobody.
///
/// The start is compared exactly. The server computes its uptime as the time of the
/// statement minus its start, in whole seconds (10.11, 11.4 and 11.8 alike), so the two
/// readings of one run are the same number whatever the clock did in between. Should a
/// version round differently, the list would be emptied too often, and the exporter's
/// idle sessions would be counted: an error that shows, unlike a client that is missing.
///
/// The list is one per process, as the exporter's pool is. Pools on different servers in
/// one process empty each other's ids, and their sessions are then counted.
pub fn note_own_session(thread_id: u64, server_started: i64) {
    let mut sessions = OWN_SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
    remember_session(&mut sessions, thread_id, server_started);
}

fn remember_session(sessions: &mut OwnSessions, thread_id: u64, server_started: i64) {
    if sessions
        .server_started
        .is_some_and(|known| known != server_started)
    {
        sessions.thread_ids.clear();
    }
    sessions.server_started = Some(server_started);
    if sessions.thread_ids.contains(&thread_id) {
        return;
    }
    if sessions.thread_ids.len() >= OWN_SESSIONS_KEPT {
        sessions.thread_ids.pop_front();
    }
    sessions.thread_ids.push_back(thread_id);
}

/// The thread ids remembered by [`note_own_session`], oldest first.
#[must_use]
pub fn own_sessions() -> Vec<u64> {
    OWN_SESSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .thread_ids
        .iter()
        .copied()
        .collect()
}

/// Set the `MariaDB` version. Call this once during startup after connecting.
pub fn set_mariadb_version(version: i32) {
    let cell = MARIADB_VERSION.get_or_init(|| ArcSwap::from_pointee(0));
    cell.store(Arc::new(version));
}

/// Get the `MariaDB` version number.
/// Returns 0 if not set (should never happen in production).
#[inline]
pub fn get_mariadb_version() -> i32 {
    MARIADB_VERSION.get().map_or(0, |v| **v.load())
}

/// Check if `MariaDB` version is at least the specified minimum.
#[inline]
#[must_use]
pub fn is_mariadb_version_at_least(min_version: i32) -> bool {
    get_mariadb_version() >= min_version
}

/// Parse `MariaDB` version string into an integer (e.g., "10.5.8-MariaDB" -> 100508).
/// Returns 0 if parsing fails.
#[must_use]
pub fn parse_mariadb_version(version_string: &str) -> i32 {
    let (_, num) = normalize_mariadb_version(version_string);
    #[allow(clippy::cast_possible_truncation)]
    let res = num as i32;
    res
}

/// Parse and normalize `MariaDB` version string.
/// Returns a tuple of (`normalized_string`, `version_number`).
/// e.g. "10.5.8-MariaDB" -> ("10.5.8", 100508)
///      "11.4" -> ("11.4.0", 110400)
///
/// # Panics
///
/// Panics if the regex cannot be compiled (should never happen).
#[must_use]
pub fn normalize_mariadb_version(version_string: &str) -> (String, i64) {
    // Regex to capture major, optional minor, optional patch
    // Matches start of string or after whitespace/common separators if needed,
    // but usually version strings from SELECT VERSION() start with the number.
    // We use a slightly more permissive regex than before.
    static RE: OnceCell<Regex> = OnceCell::new();
    let re = RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^(\d+)(?:\.(\d+))?(?:\.(\d+))?").expect("Invalid regex")
    });

    if let Some(caps) = re.captures(version_string) {
        let major = caps
            .get(1)
            .map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(0));
        let minor = caps
            .get(2)
            .map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(0));
        let patch = caps
            .get(3)
            .map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(0));

        let normalized = format!("{major}.{minor}.{patch}");
        let num = major * 10000 + minor * 100 + patch;

        (normalized, num)
    } else {
        ("0.0.0".to_string(), 0)
    }
}

fn parse_database_from_dsn(dsn: &SecretString) -> Option<String> {
    Url::parse(dsn.expose_secret()).ok().and_then(|url| {
        let db = url.path().trim_start_matches('/');
        if db.is_empty() {
            None
        } else {
            Some(db.to_string())
        }
    })
}

/// Initialize (idempotent) the base connect options from the provided DSN (`SecretString`).
/// Also records the default database name.
///
/// # Errors
///
/// Returns an error if DSN parsing fails
pub fn set_base_connect_options_from_dsn(dsn: &SecretString) -> Result<()> {
    if BASE.get().is_none() {
        let opts = MySqlConnectOptions::from_str(dsn.expose_secret())?;
        let dbname = parse_database_from_dsn(dsn).unwrap_or_else(|| "mysql".to_string());
        // The first pair stays. A caller that arrived at the same time with another DSN
        // changes nothing, not even half of it.
        let _ = BASE.set((ArcSwap::from_pointee(opts), dbname));
    }

    Ok(())
}

/// Puts `options` in the place of the base connect options, for the connections that
/// [`open_db_connection`] opens from now on.
///
/// For renewed TLS files: the options are built from the same DSN and carry the files'
/// contents; see `exporter::tls_files`. Does nothing before the base options are set.
pub(crate) fn replace_base_connect_options(options: MySqlConnectOptions) {
    if let Some((base, _)) = BASE.get() {
        base.store(Arc::new(options));
    }
}

/// A connection error as text for a log line or a response.
///
/// `SQLx` and the PEM parser quote what they could not parse: a certificate bundle
/// given inline, or the bytes of a line of a key file as a list of numbers. Such a
/// message is replaced as a whole; every other error is returned as it is.
pub(crate) fn printable_connect_error(error: &sqlx::Error) -> String {
    let text = error.to_string();
    if !matches!(error, sqlx::Error::Tls(_) | sqlx::Error::Configuration(_)) {
        return text;
    }
    let bytes_as_numbers = text
        .as_bytes()
        .windows(2)
        .any(|pair| matches!(pair, [b'[', digit] if digit.is_ascii_digit()));
    // `Invalid certificate file: <path>` names a file; without `file:` the bundle follows.
    let quoted_bundle =
        text.contains("Invalid certificate") && !text.contains("Invalid certificate file: ");
    if bytes_as_numbers
        || quoted_bundle
        || ["-----", "section", "base64"]
            .iter()
            .any(|marker| text.contains(marker))
    {
        return "a TLS certificate or key cannot be parsed as PEM".to_string();
    }
    text
}

/// [`printable_connect_error`] for an error that may hold a connection error.
pub(crate) fn printable_error(error: &anyhow::Error) -> String {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<sqlx::Error>())
        .map(|cause| (cause.to_string(), printable_connect_error(cause)))
        .find(|(text, printable)| text != printable)
        .map_or_else(|| error.to_string(), |(_, printable)| printable)
}

/// Returns the default database name derived from the DSN, if available.
#[inline]
pub fn get_default_database() -> Option<&'static str> {
    BASE.get().map(|(_, dbname)| dbname.as_str())
}

/// Build connect options for a specific database name based on the base DSN.
///
/// # Errors
///
/// Returns an error if base options are not initialized
pub fn connect_options_for_db(datname: &str) -> Result<MySqlConnectOptions> {
    let (base, _) = BASE.get().ok_or_else(|| {
        anyhow!("BASE_OPTS not set; call set_base_connect_options_from_dsn() at startup")
    })?;
    // `database` keeps the TLS connector these options have built, so every database
    // shares the one that was verified.
    Ok(MySqlConnectOptions::clone(&base.load()).database(datname))
}

/// Open a fresh connection to the specified non-default database.
///
/// Connections are intentionally **not** pooled or cached: the caller runs a single scrape
/// query and calls `sqlx::Connection::close` on both success and error to close gracefully.
/// Dropping the connection still closes its socket when cancelled. This keeps the per-database
/// connection footprint bounded and independent of the number of databases, instead of
/// pinning one persistent connection per database (which would exhaust `max_connections` on
/// large or connection-constrained clusters). The default database must use the shared pool
/// created at startup.
///
/// `MariaDB` collectors generally read every schema from the shared connection via
/// `information_schema`, so this helper exists for the rare collector that must run a query
/// *in the context of* another database. If you add such a collector, use this (ephemeral)
/// helper — never reintroduce a per-database pool/connection cache.
///
/// # Errors
///
/// Returns an error if called for the default database, or if the connection fails.
pub async fn open_db_connection(datname: &str) -> Result<MySqlConnection> {
    if let Some(def) = get_default_database()
        && def == datname
    {
        return Err(anyhow!(
            "open_db_connection called for default database; use shared pool"
        ));
    }

    let opts = connect_options_for_db(datname)?;
    // The error keeps its type, which callers may inspect, unless its text quotes a TLS
    // file.
    MySqlConnection::connect_with(&opts).await.map_err(|error| {
        let printable = printable_connect_error(&error);
        if printable == error.to_string() {
            error.into()
        } else {
            anyhow!(printable)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_sessions() -> OwnSessions {
        OwnSessions {
            server_started: None,
            thread_ids: VecDeque::new(),
        }
    }

    /// No other unit test sets the base options, so this one finds its own.
    #[test]
    fn renewed_options_are_used_for_the_connections_opened_from_then_on() -> Result<()> {
        set_base_connect_options_from_dsn(&SecretString::from(
            "mysql://probe@first.example:3307/app",
        ))?;
        assert_eq!(connect_options_for_db("other")?.get_host(), "first.example");

        replace_base_connect_options(MySqlConnectOptions::from_str(
            "mysql://probe@renewed.example:3308/app",
        )?);
        let renewed = connect_options_for_db("other")?;
        assert_eq!(renewed.get_host(), "renewed.example");
        assert_eq!(renewed.get_port(), 3308);
        assert_eq!(renewed.get_database(), Some("other"));
        // The default database is the DSN's, which renewed options do not change.
        assert_eq!(get_default_database(), Some("app"));
        Ok(())
    }

    #[test]
    fn a_connection_error_that_quotes_a_tls_file_is_replaced() {
        const REPLACED: &str = "a TLS certificate or key cannot be parsed as PEM";
        // What the PEM parser says of a key file whose lines were joined: the bytes of
        // the line, which is the key.
        for quoting in [
            "missing section end marker: [45, 45, 45, 45, 45, 69, 78, 68]",
            "illegal section start: [45, 45, 45, 45, 45, 66, 69, 71, 73, 78]",
            "base64 decode error: invalid character",
            "Invalid certificate -----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
        ] {
            assert_eq!(
                printable_connect_error(&sqlx::Error::Tls(quoting.into())),
                REPLACED,
                "{quoting}"
            );
            assert_eq!(
                printable_connect_error(&sqlx::Error::Configuration(quoting.into())),
                REPLACED,
                "{quoting}"
            );
            // Also where a collector handed it on with a note of its own.
            let wrapped = anyhow::Error::from(sqlx::Error::Configuration(quoting.into()))
                .context("reading the schema sizes");
            assert_eq!(printable_error(&wrapped), REPLACED, "{quoting}");
        }
        // Errors that say what is wrong without quoting anything stay as they are.
        for plain in [
            sqlx::Error::Tls("invalid peer certificate: UnknownIssuer".into()),
            sqlx::Error::Tls("Invalid certificate file: /tls/ca.crt".into()),
            sqlx::Error::Configuration("user auth key and certs must be given together".into()),
            sqlx::Error::Protocol("unexpected packet [1, 2, 3] with a section".into()),
            sqlx::Error::PoolTimedOut,
        ] {
            assert_eq!(printable_connect_error(&plain), plain.to_string());
        }
        let wrapped = anyhow::Error::from(sqlx::Error::PoolTimedOut).context("schema sizes");
        assert_eq!(printable_error(&wrapped), "schema sizes");
    }

    #[test]
    fn sessions_of_one_server_run_are_remembered_once_each() {
        let mut sessions = no_sessions();
        for thread_id in [5, 6, 6, 7] {
            remember_session(&mut sessions, thread_id, 1_797_542_054);
        }
        assert_eq!(sessions.thread_ids, [5, 6, 7]);
    }

    /// Measured on 11.4: thread ids 5 to 10 before a restart, 4, 5 and 6 after it. The
    /// ids 5 and 6 of the first run are other clients' sessions in the second.
    #[test]
    fn a_restarted_server_gets_its_thread_ids_forgotten() {
        let mut sessions = no_sessions();
        for thread_id in [5, 6, 7] {
            remember_session(&mut sessions, thread_id, 1_797_542_000);
        }
        // A second later is another run: the start of one run is always the same number.
        remember_session(&mut sessions, 41, 1_797_542_001);
        assert_eq!(sessions.thread_ids, [41]);

        // Also when the clock of the server went back between the two runs.
        remember_session(&mut sessions, 4, 1_797_541_000);
        assert_eq!(sessions.thread_ids, [4]);
    }

    #[test]
    fn only_the_newest_sessions_are_kept() {
        let mut sessions = no_sessions();
        let kept = u64::try_from(OWN_SESSIONS_KEPT).unwrap_or(u64::MAX);
        for thread_id in 1..=kept + 3 {
            remember_session(&mut sessions, thread_id, 1_797_542_054);
        }
        assert_eq!(sessions.thread_ids.len(), OWN_SESSIONS_KEPT);
        assert_eq!(sessions.thread_ids.front(), Some(&4));
        assert_eq!(sessions.thread_ids.back(), Some(&(kept + 3)));
    }

    #[test]
    fn test_set_and_get_exclusions() {
        set_excluded_databases(vec![
            "mysql".into(),
            "information_schema".into(),
            "information_schema".into(),
            " ".into(),
        ]);

        let got = get_excluded_databases();
        assert_eq!(
            got,
            &["mysql".to_string(), "information_schema".to_string()]
        );
        assert!(is_database_excluded("mysql"));
        assert!(!is_database_excluded("not_there"));
    }

    #[test]
    fn test_mariadb_version_utilities() {
        // Reset global state for test isolation
        if let Some(cell) = MARIADB_VERSION.get() {
            cell.store(Arc::new(0));
        }

        assert_eq!(get_mariadb_version(), 0);
        assert!(!is_mariadb_version_at_least(100_000));

        set_mariadb_version(100_500);
        assert_eq!(get_mariadb_version(), 100_500);
        assert!(is_mariadb_version_at_least(100_000));
        assert!(!is_mariadb_version_at_least(200_000));
    }

    #[test]
    fn test_parse_mariadb_version() {
        assert_eq!(parse_mariadb_version("10.5.8-MariaDB"), 100_508);
        assert_eq!(parse_mariadb_version("10.11.2"), 101_102);
        assert_eq!(parse_mariadb_version("5.7.33"), 50_733);
        assert_eq!(parse_mariadb_version("11.4"), 110_400); // New case
        assert_eq!(parse_mariadb_version("12"), 120_000); // New case
        assert_eq!(parse_mariadb_version("invalid"), 0);
        assert_eq!(parse_mariadb_version(""), 0);
    }

    #[test]
    fn test_normalize_mariadb_version() {
        assert_eq!(
            normalize_mariadb_version("10.5.8-MariaDB"),
            ("10.5.8".to_string(), 100_508)
        );
        assert_eq!(
            normalize_mariadb_version("11.4"),
            ("11.4.0".to_string(), 110_400)
        );
        assert_eq!(
            normalize_mariadb_version("12"),
            ("12.0.0".to_string(), 120_000)
        );
        assert_eq!(
            normalize_mariadb_version("invalid"),
            ("0.0.0".to_string(), 0)
        );
    }

    #[test]
    fn test_parse_database_from_dsn() {
        let dsn = SecretString::new("mysql://root:pass@localhost:3306/mydb".into());
        assert_eq!(parse_database_from_dsn(&dsn), Some("mydb".to_string()));

        let socket_dsn = SecretString::new("mysql:///mysql?socket=/var/run/mysqld.sock".into());
        assert_eq!(
            parse_database_from_dsn(&socket_dsn),
            Some("mysql".to_string())
        );
    }
}
