use crate::collectors::{
    Collected, Collector, NO_LABELS,
    util::{DeniedOnce, QueryFailure, classify_query_error, own_sessions},
};
use anyhow::Result;
use futures::future::BoxFuture;
use prometheus::{GaugeVec, IntGaugeVec, Opts, Registry};
use sqlx::MySqlPool;
use std::collections::BTreeMap;
use tracing::{debug, instrument};

/// How many accounts get a series: the ones with the most sessions.
pub const MAX_USERS: usize = 20;

/// The ages, in seconds, that open transactions are counted against.
pub const TRANSACTION_AGES: [i64; 3] = [60, 300, 3600];

/// The transaction states `INNODB_TRX` reports. Each gets a series, at 0 when no
/// transaction is in it; any other value the server may report is counted as `other`.
const TRANSACTION_STATES: [(&str, &str); 4] = [
    ("RUNNING", "running"),
    ("LOCK WAIT", "lock_wait"),
    ("ROLLING BACK", "rolling_back"),
    ("COMMITTING", "committing"),
];

/// Threads of the server itself: replication threads and the event scheduler. They are
/// counted by command, but they are neither an account's sessions nor client statements.
const SYSTEM_USERS: [&str; 2] = ["system user", "event_scheduler"];

/// The commands by which a client has the server do something, and whose time is
/// therefore how long that has taken.
///
/// Named one by one, because the other commands are not a short list of exceptions: an
/// idle session (`Sleep`), background threads (`Daemon`), a replica that is being sent the
/// binary log for as long as it is connected (`Binlog Dump`) or is registering
/// (`Register Slave`), and a connection that has not logged in yet (`Connect`, measured: a
/// TCP connection that never answers the handshake shows as `Connect` with a growing
/// time). `Long Data` is not a statement either: it hands over a parameter of a prepared
/// statement that has yet to be executed.
const STATEMENT_COMMANDS: [&str; 14] = [
    "Query",
    "Execute",
    "Bulk_execute",
    "Prepare",
    "Fetch",
    "Field List",
    "Init DB",
    "Create DB",
    "Drop DB",
    "Refresh",
    "Shutdown",
    "Kill",
    "Change user",
    "Reset connection",
];

const SESSIONS: &str = "mariadb_info_schema_processlist_sessions";
const SESSIONS_BY_USER: &str = "mariadb_info_schema_processlist_sessions_by_user";
const LONGEST_STATEMENT: &str = "mariadb_info_schema_processlist_longest_statement_seconds";
const TRANSACTIONS: &str = "mariadb_info_schema_innodb_trx_transactions";
const OLDEST_TRANSACTION: &str = "mariadb_info_schema_innodb_trx_oldest_transaction_seconds";
const TRANSACTIONS_OLDER_THAN: &str = "mariadb_info_schema_innodb_trx_transactions_older_than";
const IDLE_IN_TRANSACTION: &str = "mariadb_info_schema_innodb_trx_idle_sessions";

/// One group of sessions: user, command, state, how many, and the longest `TIME_MS` among
/// them in seconds.
type SessionRow = (String, String, String, i64, f64);

/// The transactions in one state: state, how many, the age of the oldest in seconds, how
/// many are older than each of [`TRANSACTION_AGES`], and how many belong to an idle session.
type TransactionRow = (String, i64, i64, i64, i64, i64, i64);

/// Who is connected, doing what, and for how long (opt-in).
///
/// Read from `information_schema.PROCESSLIST` and `information_schema.INNODB_TRX`. The
/// statement text is never read. Labels are bounded: the command is one of the server's
/// own, the state is reduced to a fixed set by [`state_class`], and only [`MAX_USERS`]
/// accounts get a series.
///
/// The exporter's own sessions are left out: the one that runs the queries by
/// `CONNECTION_ID()`, the others of its pool by the thread ids the pool recorded.
///
/// Both tables need the `PROCESS` privilege. Without it `PROCESSLIST` does not fail: it
/// lists the account's own sessions only, and counting those would understate everything.
/// `INNODB_TRX` does fail then, so it is read first, and a refusal skips the collector.
///
/// A transaction is in `INNODB_TRX` from its first read or write of an `InnoDB` table: a
/// session that has only run `START TRANSACTION`, or has touched other engines only, is
/// not counted as inside a transaction.
#[derive(Clone)]
pub struct ActivityCollector {
    sessions: IntGaugeVec,
    sessions_by_user: IntGaugeVec,
    longest_statement: GaugeVec,
    transactions: IntGaugeVec,
    oldest_transaction: GaugeVec,
    transactions_older_than: IntGaugeVec,
    idle_in_transaction: IntGaugeVec,
    denied: DeniedOnce,
}

impl ActivityCollector {
    /// Create a new `activity` collector.
    ///
    /// # Panics
    ///
    /// Panics if metric names are invalid (should not occur with static names).
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let sessions = IntGaugeVec::new(
            Opts::new(
                SESSIONS,
                "Sessions by command and state class, without the exporter's own",
            ),
            &["command", "state"],
        )
        .expect("valid mariadb_info_schema_processlist_sessions metric");

        let sessions_by_user = IntGaugeVec::new(
            Opts::new(
                SESSIONS_BY_USER,
                "Sessions of the 20 accounts with the most sessions, without server threads \
                 and the exporter's own",
            ),
            &["user"],
        )
        .expect("valid mariadb_info_schema_processlist_sessions_by_user metric");

        let longest_statement = GaugeVec::new(
            Opts::new(
                LONGEST_STATEMENT,
                "Run time of the client statement that has run longest; 0 when none is running",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_info_schema_processlist_longest_statement_seconds metric");

        let transactions = IntGaugeVec::new(
            Opts::new(TRANSACTIONS, "Open InnoDB transactions by state"),
            &["state"],
        )
        .expect("valid mariadb_info_schema_innodb_trx_transactions metric");

        let oldest_transaction = GaugeVec::new(
            Opts::new(
                OLDEST_TRANSACTION,
                "Age of the oldest open InnoDB transaction; 0 when none is open",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_info_schema_innodb_trx_oldest_transaction_seconds metric");

        let transactions_older_than = IntGaugeVec::new(
            Opts::new(
                TRANSACTIONS_OLDER_THAN,
                "Open InnoDB transactions older than the given number of seconds",
            ),
            &["seconds"],
        )
        .expect("valid mariadb_info_schema_innodb_trx_transactions_older_than metric");

        let idle_in_transaction = IntGaugeVec::new(
            Opts::new(
                IDLE_IN_TRANSACTION,
                "Sessions that are idle inside an open InnoDB transaction",
            ),
            &NO_LABELS,
        )
        .expect("valid mariadb_info_schema_innodb_trx_idle_sessions metric");

        Self {
            sessions,
            sessions_by_user,
            longest_statement,
            transactions,
            oldest_transaction,
            transactions_older_than,
            idle_in_transaction,
            denied: DeniedOnce::default(),
        }
    }

    /// Sessions by command and state class, for tests that seed or read series.
    #[must_use]
    pub const fn sessions(&self) -> &IntGaugeVec {
        &self.sessions
    }

    /// Open transactions by state, for tests that seed or read series.
    #[must_use]
    pub const fn transactions(&self) -> &IntGaugeVec {
        &self.transactions
    }

    #[instrument(skip(self, pool), level = "debug")]
    async fn collect_inner(&self, pool: &MySqlPool) -> Result<Collected> {
        // One connection for both statements: `CONNECTION_ID()` then names the same
        // session in each, and the two readings are as close together as they can be.
        let mut conn = pool.acquire().await?;
        let own = not_these(&own_sessions());

        let transactions = match read_transactions(&mut conn, &own).await {
            Ok(rows) => Some(rows),
            Err(e) => match classify_query_error(&e) {
                // A server without InnoDB still has sessions.
                QueryFailure::Absent => {
                    debug!(error = %e, "information_schema.INNODB_TRX unavailable");
                    None
                }
                QueryFailure::Denied => {
                    self.denied
                        .report("information_schema.INNODB_TRX (PROCESS privilege)", &e);
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        };

        let sessions = match read_sessions(&mut conn, &own).await {
            Ok(rows) => rows,
            Err(e) => match classify_query_error(&e) {
                QueryFailure::Absent => {
                    debug!(error = %e, "information_schema.PROCESSLIST unavailable; skipping");
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Denied => {
                    self.denied.report("information_schema.PROCESSLIST", &e);
                    return Ok(Collected::Skipped);
                }
                QueryFailure::Fault => return Err(e.into()),
            },
        };

        // Only now, with both results in hand: a fault above must leave the last snapshot
        // whole, not half replaced.
        self.publish_sessions(&sessions);
        self.publish_transactions(transactions.as_deref());
        Ok(Collected::Fresh)
    }

    /// Replace the session families with what `rows` say.
    fn publish_sessions(&self, rows: &[SessionRow]) {
        let mut by_class: BTreeMap<(&str, &'static str), i64> = BTreeMap::new();
        let mut by_user: BTreeMap<&str, i64> = BTreeMap::new();
        let mut longest = 0.0_f64;

        for (user, command, state, sessions, seconds) in rows {
            let class = by_class
                .entry((command.as_str(), state_class(state)))
                .or_default();
            *class = class.saturating_add(*sessions);

            if SYSTEM_USERS.contains(&user.as_str()) {
                continue;
            }
            let of_user = by_user.entry(user.as_str()).or_default();
            *of_user = of_user.saturating_add(*sessions);
            if STATEMENT_COMMANDS.contains(&command.as_str()) {
                longest = longest.max(*seconds);
            }
        }

        self.sessions.reset();
        for ((command, state), sessions) in by_class {
            self.sessions
                .with_label_values(&[command, state])
                .set(sessions);
        }

        // Most sessions first; the name decides between equals, so that the 20th place
        // does not change hands from scrape to scrape.
        let mut users: Vec<(&str, i64)> = by_user.into_iter().collect();
        users.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        self.sessions_by_user.reset();
        for (user, sessions) in users.into_iter().take(MAX_USERS) {
            self.sessions_by_user
                .with_label_values(&[user])
                .set(sessions);
        }

        self.longest_statement
            .with_label_values(&NO_LABELS)
            .set(longest);
    }

    /// Replace the transaction families with what `rows` say, or remove them when the
    /// server has no `INNODB_TRX` to read: unknown is not "no transaction".
    fn publish_transactions(&self, rows: Option<&[TransactionRow]>) {
        self.transactions.reset();
        self.oldest_transaction.reset();
        self.transactions_older_than.reset();
        self.idle_in_transaction.reset();
        let Some(rows) = rows else {
            return;
        };

        let mut by_state: BTreeMap<&'static str, i64> = TRANSACTION_STATES
            .iter()
            .map(|(_, label)| (*label, 0))
            .collect();
        let mut oldest = 0_i64;
        let mut older_than = [0_i64; TRANSACTION_AGES.len()];
        let mut idle = 0_i64;

        for (state, transactions, age, over_a, over_b, over_c, idle_sessions) in rows {
            let label = TRANSACTION_STATES
                .iter()
                .find(|(reported, _)| reported == state)
                .map_or("other", |(_, label)| *label);
            let in_state = by_state.entry(label).or_default();
            *in_state = in_state.saturating_add(*transactions);
            oldest = oldest.max(*age);
            for (total, over) in older_than.iter_mut().zip([over_a, over_b, over_c]) {
                *total = total.saturating_add(*over);
            }
            idle = idle.saturating_add(*idle_sessions);
        }

        for (state, transactions) in by_state {
            self.transactions
                .with_label_values(&[state])
                .set(transactions);
        }
        self.oldest_transaction
            .with_label_values(&NO_LABELS)
            .set(crate::collectors::i64_to_f64(oldest));
        for (age, transactions) in TRANSACTION_AGES.iter().zip(older_than) {
            self.transactions_older_than
                .with_label_values(&[age.to_string().as_str()])
                .set(transactions);
        }
        self.idle_in_transaction
            .with_label_values(&NO_LABELS)
            .set(idle);
    }
}

/// `AND <column> NOT IN (..)` for the exporter's other sessions, or nothing when none is
/// known. The ids are numbers the server gave out, never text.
fn not_these(own: &[u64]) -> String {
    if own.is_empty() {
        return String::new();
    }
    let ids = own
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!(" NOT IN ({ids})")
}

/// Sessions grouped by account, command and state.
///
/// The names are grouped as bytes: account names are case-sensitive, the collation of
/// these columns is not. `MIN()` of a group that is equal byte for byte is that value, and
/// keeps the statement valid under `ONLY_FULL_GROUP_BY`.
async fn read_sessions(
    conn: &mut sqlx::MySqlConnection,
    own: &str,
) -> Result<Vec<SessionRow>, sqlx::Error> {
    let others = if own.is_empty() {
        String::new()
    } else {
        format!(" AND ID{own}")
    };
    let query = format!(
        "SELECT MIN(USER), MIN(COMMAND), MIN(COALESCE(STATE, '')),
                CAST(COUNT(*) AS SIGNED),
                CAST(COALESCE(MAX(TIME_MS), 0) AS DOUBLE) / 1000e0
         FROM information_schema.PROCESSLIST
         WHERE ID <> CONNECTION_ID(){others}
         GROUP BY BINARY USER, BINARY COMMAND, BINARY COALESCE(STATE, '')"
    );
    sqlx::query_as::<_, SessionRow>(sqlx::AssertSqlSafe(query))
        .fetch_all(conn)
        .await
}

/// SQL for the age in seconds of a transaction that started at `started`, a time of day
/// in the server's system time zone, which is what `INNODB_TRX.trx_started` is whatever
/// the session's time zone.
///
/// Both ends are taken to UTC before they are compared. Compared with `NOW()`, a session
/// nine hours ahead read nine hours too many. Compared as times of day in the system
/// time zone, a transaction open while the clocks changed read an hour too few or too
/// many for as long as it lived (measured in `America/New_York`: 10800 for four hours
/// across the change in autumn, 7200 for one hour across the one in spring).
///
/// One error is left, because the server gives the start without its offset: a
/// transaction begun in the hour before clocks go back is taken to have begun in the
/// hour after, the same times of day, and reads up to an hour too young. Its age is never
/// negative. A server whose time zone has no daylight saving is not affected.
#[must_use]
pub fn transaction_age_sql(started: &str) -> String {
    format!(
        "GREATEST(TIMESTAMPDIFF(SECOND, CONVERT_TZ({started}, 'SYSTEM', '+00:00'), \
         UTC_TIMESTAMP()), 0)"
    )
}

/// Open transactions grouped by state.
///
/// Should the server report a start that cannot be converted (`trx_started` is not
/// nullable, and only a zero date converts to `NULL`), the transaction is counted, without
/// an age.
async fn read_transactions(
    conn: &mut sqlx::MySqlConnection,
    own: &str,
) -> Result<Vec<TransactionRow>, sqlx::Error> {
    let others = if own.is_empty() {
        String::new()
    } else {
        format!(" AND trx_mysql_thread_id{own}")
    };
    let [age_a, age_b, age_c] = TRANSACTION_AGES;
    let age = transaction_age_sql("trx_started");
    let query = format!(
        "SELECT t.trx_state,
                CAST(COUNT(*) AS SIGNED),
                CAST(COALESCE(MAX(t.age), 0) AS SIGNED),
                CAST(COALESCE(SUM(t.age > {age_a}), 0) AS SIGNED),
                CAST(COALESCE(SUM(t.age > {age_b}), 0) AS SIGNED),
                CAST(COALESCE(SUM(t.age > {age_c}), 0) AS SIGNED),
                CAST(COALESCE(SUM(p.COMMAND = 'Sleep'), 0) AS SIGNED)
         FROM (SELECT trx_state, trx_mysql_thread_id, {age} AS age
               FROM information_schema.INNODB_TRX
               WHERE trx_mysql_thread_id <> CONNECTION_ID(){others}) t
         LEFT JOIN information_schema.PROCESSLIST p ON p.ID = t.trx_mysql_thread_id
         GROUP BY t.trx_state"
    );
    sqlx::query_as::<_, TransactionRow>(sqlx::AssertSqlSafe(query))
        .fetch_all(conn)
        .await
}

/// Reduces the free text of `PROCESSLIST.STATE` to a fixed set of label values.
///
/// The waits named here are the ones seen on `MariaDB` 11.4: `Waiting for table metadata
/// lock` (a statement behind an open transaction or `LOCK TABLES`), `Waiting for table
/// level lock` (a write behind a read on a table-locking engine), `Waiting for backup
/// lock` (behind `FLUSH TABLES WITH READ LOCK` or a backup), `User sleep` (`SLEEP()`) and
/// `User lock` (`GET_LOCK()`). A session waiting for a row lock has no state of its own
/// here; it is a transaction in state `lock_wait`.
#[must_use]
pub fn state_class(state: &str) -> &'static str {
    let state = state.trim().to_ascii_lowercase();
    if state.is_empty() {
        return "none";
    }
    if state.starts_with("waiting") {
        return if state.ends_with("metadata lock") {
            "waiting_for_metadata_lock"
        } else if state == "waiting for table level lock" {
            "waiting_for_table_lock"
        } else if state == "waiting for backup lock" {
            "waiting_for_backup_lock"
        } else {
            "waiting_other"
        };
    }
    match state.as_str() {
        "user sleep" => "user_sleep",
        "user lock" => "user_lock",
        _ => "other",
    }
}

impl Default for ActivityCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for ActivityCollector {
    fn name(&self) -> &'static str {
        "activity"
    }

    #[instrument(
        skip(self, registry),
        level = "info",
        err,
        fields(collector = "activity")
    )]
    fn register_metrics(&self, registry: &Registry) -> Result<()> {
        registry.register(Box::new(self.sessions.clone()))?;
        registry.register(Box::new(self.sessions_by_user.clone()))?;
        registry.register(Box::new(self.longest_statement.clone()))?;
        registry.register(Box::new(self.transactions.clone()))?;
        registry.register(Box::new(self.oldest_transaction.clone()))?;
        registry.register(Box::new(self.transactions_older_than.clone()))?;
        registry.register(Box::new(self.idle_in_transaction.clone()))?;
        Ok(())
    }

    #[instrument(skip(self, pool), level = "info", err, fields(collector = "activity", otel.kind = "internal"))]
    fn collect_once<'a>(&'a self, pool: &'a MySqlPool) -> BoxFuture<'a, Result<Collected>> {
        Box::pin(async move { self.collect_inner(pool).await })
    }

    fn reset_metrics(&self) {
        self.sessions.reset();
        self.sessions_by_user.reset();
        self.longest_statement.reset();
        self.transactions.reset();
        self.oldest_transaction.reset();
        self.transactions_older_than.reset();
        self.idle_in_transaction.reset();
    }

    fn enabled_by_default(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::published_samples;

    fn session(user: &str, command: &str, state: &str, sessions: i64, seconds: f64) -> SessionRow {
        (
            user.to_string(),
            command.to_string(),
            state.to_string(),
            sessions,
            seconds,
        )
    }

    fn sessions_in(collector: &ActivityCollector, command: &str, state: &str) -> i64 {
        collector.sessions.with_label_values(&[command, state]).get()
    }

    #[test]
    fn collector_is_named_and_opt_in() {
        let collector = ActivityCollector::new();
        assert_eq!(collector.name(), "activity");
        assert!(!collector.enabled_by_default());
    }

    #[test]
    fn states_are_reduced_to_a_fixed_set() {
        for (state, class) in [
            ("", "none"),
            ("  ", "none"),
            ("Waiting for table metadata lock", "waiting_for_metadata_lock"),
            ("Waiting for schema metadata lock", "waiting_for_metadata_lock"),
            ("Waiting for stored procedure metadata lock", "waiting_for_metadata_lock"),
            ("Waiting for table level lock", "waiting_for_table_lock"),
            ("Waiting for backup lock", "waiting_for_backup_lock"),
            ("Waiting for table flush", "waiting_other"),
            ("waiting for handler commit", "waiting_other"),
            ("User sleep", "user_sleep"),
            ("User lock", "user_lock"),
            ("Sending data", "other"),
            ("Updating", "other"),
            ("some state of a plugin nobody has heard of", "other"),
        ] {
            assert_eq!(state_class(state), class, "{state:?}");
        }
    }

    #[test]
    fn sessions_are_summed_per_command_and_state_class() {
        let collector = ActivityCollector::new();
        collector.publish_sessions(&[
            session("app", "Sleep", "", 5, 100.0),
            session("batch", "Sleep", "", 2, 4000.0),
            session("app", "Query", "Sending data", 3, 2.5),
            session("app", "Query", "Updating", 1, 7.25),
            session("ddl", "Query", "Waiting for table metadata lock", 1, 30.0),
            session("app", "Execute", "Waiting for table metadata lock", 4, 12.0),
        ]);

        assert_eq!(sessions_in(&collector, "Sleep", "none"), 7);
        assert_eq!(sessions_in(&collector, "Query", "other"), 4);
        assert_eq!(sessions_in(&collector, "Query", "waiting_for_metadata_lock"), 1);
        assert_eq!(sessions_in(&collector, "Execute", "waiting_for_metadata_lock"), 4);
        assert_eq!(published_samples(&collector.sessions), 4);
        // The longest statement, not the longest idle time.
        let longest = collector.longest_statement.with_label_values(&NO_LABELS).get();
        assert!((longest - 30.0).abs() < f64::EPSILON, "{longest}");
    }

    #[test]
    fn server_threads_are_counted_by_command_only() {
        let collector = ActivityCollector::new();
        collector.publish_sessions(&[
            session("system user", "Slave_SQL", "Slave has read all relay log", 1, 90_000.0),
            session("event_scheduler", "Daemon", "Waiting on empty queue", 1, 500_000.0),
            session("repl", "Binlog Dump", "Master has sent all binlog to slave", 1, 80_000.0),
            session("app", "Query", "Sending data", 1, 1.5),
        ]);

        assert_eq!(sessions_in(&collector, "Slave_SQL", "other"), 1);
        assert_eq!(sessions_in(&collector, "Daemon", "waiting_other"), 1);
        // An account's sessions: the replica's and the application's, not the threads.
        assert_eq!(published_samples(&collector.sessions_by_user), 2);
        assert_eq!(collector.sessions_by_user.with_label_values(&["repl"]).get(), 1);
        // None of the three long times is a statement's.
        let longest = collector.longest_statement.with_label_values(&NO_LABELS).get();
        assert!((longest - 1.5).abs() < f64::EPSILON, "{longest}");
    }

    /// Measured: a TCP connection that never answers the handshake is listed as
    /// `unauthenticated user`, `Connect`, with a time that grows until the server gives
    /// up on it.
    #[test]
    fn a_connection_that_is_not_a_statement_has_no_run_time() {
        let collector = ActivityCollector::new();
        collector.publish_sessions(&[
            session("unauthenticated user", "Connect", "Reading from net", 1, 9.0),
            session("repl", "Register Slave", "", 1, 40.0),
            session("app", "Quit", "", 1, 30.0),
            session("app", "Long Data", "", 1, 20.0),
            session("app", "A command of a later version", "", 1, 500.0),
            session("app", "Execute", "Updating", 1, 2.5),
            session("app", "Fetch", "", 1, 0.5),
        ]);

        // Sessions all the same.
        assert_eq!(sessions_in(&collector, "Connect", "other"), 1);
        assert_eq!(collector.sessions_by_user.with_label_values(&["app"]).get(), 5);
        let longest = collector.longest_statement.with_label_values(&NO_LABELS).get();
        assert!((longest - 2.5).abs() < f64::EPSILON, "{longest}");
    }

    #[test]
    fn every_statement_command_counts_as_one() {
        for command in STATEMENT_COMMANDS {
            let collector = ActivityCollector::new();
            collector.publish_sessions(&[session("app", command, "", 1, 12.0)]);
            let longest = collector.longest_statement.with_label_values(&NO_LABELS).get();
            assert!((longest - 12.0).abs() < f64::EPSILON, "{command}: {longest}");
        }
    }

    #[test]
    fn only_the_accounts_with_the_most_sessions_get_a_series() {
        let collector = ActivityCollector::new();
        let mut rows = Vec::new();
        for n in 1..=25_i64 {
            rows.push(session(&format!("user_{n:02}"), "Sleep", "", n, 1.0));
        }
        // Equal to user_06: the name decides, and `user_05b` sorts first.
        rows.push(session("user_05b", "Sleep", "", 6, 1.0));
        collector.publish_sessions(&rows);

        assert_eq!(published_samples(&collector.sessions_by_user), MAX_USERS);
        let published = |user: &str| {
            collector
                .sessions_by_user
                .get_metric_with_label_values(&[user])
                .map(|gauge| gauge.get())
        };
        // 26 accounts, 20 places: user_25 down to user_07, then user_05b before user_06.
        assert_eq!(published("user_25").ok(), Some(25));
        assert_eq!(published("user_07").ok(), Some(7));
        assert_eq!(published("user_05b").ok(), Some(6));
        assert_eq!(published_samples(&collector.sessions_by_user), MAX_USERS);
        collector.publish_sessions(&rows);
        let families = prometheus::core::Collector::collect(&collector.sessions_by_user);
        let users: Vec<&str> = families
            .iter()
            .flat_map(|family| family.get_metric().iter())
            .flat_map(|metric| metric.get_label().iter())
            .map(prometheus::proto::LabelPair::value)
            .collect();
        assert!(!users.contains(&"user_06"), "{users:?}");
        assert!(!users.contains(&"user_01"), "{users:?}");
    }

    #[test]
    fn no_session_is_a_result() {
        let collector = ActivityCollector::new();
        collector.publish_sessions(&[session("app", "Query", "Updating", 2, 9.0)]);
        collector.publish_sessions(&[]);

        assert_eq!(published_samples(&collector.sessions), 0);
        assert_eq!(published_samples(&collector.sessions_by_user), 0);
        // Nothing runs: the longest statement is 0 seconds old, and that is known.
        assert_eq!(published_samples(&collector.longest_statement), 1);
        let longest = collector.longest_statement.with_label_values(&NO_LABELS).get();
        assert!(longest.abs() < f64::EPSILON, "{longest}");
    }

    #[test]
    fn transactions_are_summed_over_their_states() {
        let collector = ActivityCollector::new();
        collector.publish_transactions(Some(&[
            ("RUNNING".to_string(), 6, 4000, 4, 2, 1, 3),
            ("LOCK WAIT".to_string(), 2, 45, 0, 0, 0, 0),
            ("SOMETHING NEW".to_string(), 1, 10, 0, 0, 0, 0),
        ]));

        let in_state = |state: &str| collector.transactions.with_label_values(&[state]).get();
        assert_eq!(in_state("running"), 6);
        assert_eq!(in_state("lock_wait"), 2);
        assert_eq!(in_state("rolling_back"), 0);
        assert_eq!(in_state("committing"), 0);
        assert_eq!(in_state("other"), 1);
        let oldest = collector.oldest_transaction.with_label_values(&NO_LABELS).get();
        assert!((oldest - 4000.0).abs() < f64::EPSILON, "{oldest}");
        let older = |seconds: &str| {
            collector
                .transactions_older_than
                .with_label_values(&[seconds])
                .get()
        };
        assert_eq!((older("60"), older("300"), older("3600")), (4, 2, 1));
        assert_eq!(collector.idle_in_transaction.with_label_values(&NO_LABELS).get(), 3);
    }

    #[test]
    fn no_transaction_reads_zero_and_no_source_reads_nothing() {
        let collector = ActivityCollector::new();
        collector.publish_transactions(Some(&[]));
        // The four states the server has, each at 0, and no `other`.
        assert_eq!(published_samples(&collector.transactions), 4);
        assert_eq!(published_samples(&collector.transactions_older_than), 3);
        assert_eq!(published_samples(&collector.oldest_transaction), 1);
        assert_eq!(published_samples(&collector.idle_in_transaction), 1);

        collector.publish_transactions(None);
        assert_eq!(published_samples(&collector.transactions), 0);
        assert_eq!(published_samples(&collector.transactions_older_than), 0);
        assert_eq!(published_samples(&collector.oldest_transaction), 0);
        assert_eq!(published_samples(&collector.idle_in_transaction), 0);
    }

    #[test]
    fn own_sessions_become_a_list_of_numbers() {
        assert_eq!(not_these(&[]), "");
        assert_eq!(not_these(&[7]), " NOT IN (7)");
        assert_eq!(not_these(&[7, 19, 4]), " NOT IN (7,19,4)");
    }

    #[test]
    fn reset_removes_every_series() {
        let collector = ActivityCollector::new();
        collector.publish_sessions(&[session("app", "Query", "Updating", 2, 9.0)]);
        collector.publish_transactions(Some(&[("RUNNING".to_string(), 1, 5, 0, 0, 0, 0)]));
        Collector::reset_metrics(&collector);
        for samples in [
            published_samples(&collector.sessions),
            published_samples(&collector.sessions_by_user),
            published_samples(&collector.longest_statement),
            published_samples(&collector.transactions),
            published_samples(&collector.oldest_transaction),
            published_samples(&collector.transactions_older_than),
            published_samples(&collector.idle_in_transaction),
        ] {
            assert_eq!(samples, 0);
        }
    }
}
