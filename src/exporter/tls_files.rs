//! Picks up renewed TLS files (`ssl-ca`, `ssl-cert`, `ssl-key`) without a restart.
//!
//! `SQLx` builds its TLS connector from those files on the first connection and caches it
//! inside the `MySqlConnectOptions` it was built for; clones of the options share that
//! cache. The exporter keeps its options for the life of the process, so a renewed CA or
//! client certificate was never read: the cached connector kept verifying against the
//! old CA and presenting the old certificate until they stopped validating, and then
//! every connection failed until a restart.
//!
//! A background task reads the files, and when they differ from the ones in use it
//! builds new options that carry those very bytes instead of the paths, opens one
//! connection with them, and only when that connection works hands them to the shared
//! pool and to the per-database connections.
//!
//! - The options hold the bytes that were compared, so what `SQLx` builds its connector
//!   from cannot differ from what was recorded as in use, whatever happens to the files
//!   in between. Once such options are installed `SQLx` reads no TLS file any more.
//! - Files that are missing, half written or wrong never replace a working connector,
//!   because they do not open a connection. The connection has to use TLS: with
//!   `ssl-mode=PREFERRED` a server without TLS accepts any files, having never seen
//!   them, so the verifying connection is made with `REQUIRED`.
//! - The verifying connection is one more than the pool's three, and the documented
//!   account may have exactly three (`MAX_USER_CONNECTIONS 3`). A server that refuses it
//!   for that limit alone has verified the files all the same; see
//!   [`refused_for_the_limit_only`]. And it is opened while no scrape runs, so that it
//!   cannot take the session a collector is about to open; see [`SessionLock`]. A scrape
//!   that arrives meanwhile waits for the milliseconds a handshake takes, and at most
//!   a second: then the connection is given up, and tried again when that scrape has
//!   ended; see [`SCRAPE_PATIENCE`].
//! - The task, not the request handlers, reads the files, in a thread of its own: a
//!   mount that stalls delays the check, and neither a scrape, a health probe nor the
//!   shutdown of the process.

use crate::collectors::session_lock::SessionLock;
use crate::collectors::util::{
    mysql_error_number, printable_connect_error, replace_base_connect_options,
};
use anyhow::{Result, anyhow, bail};
use secrecy::{ExposeSecret, SecretString};
use sqlx::{
    Connection, MySqlConnection, MySqlPool,
    mysql::{MySqlConnectOptions, MySqlSslMode},
};
use std::{
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{MissedTickBehavior, interval, timeout},
};
use tracing::{debug, error, info, warn};
use url::Url;

/// How often the files are compared. A rotation is prepared long before the old
/// certificate expires, so seconds are enough and the cost stays unnoticeable.
const CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// How long one check waits for the files. A read that takes longer is not abandoned:
/// the next check waits for the same read, so a stalled mount holds one thread, not one
/// more with every check.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a scrape waits for the verifying connection before that connection is given
/// up. A scrape has a deadline of its own (`--scrape.timeout-ms`), and a server that is
/// slow to accept a new connection may still answer on the ones the pool has.
///
/// One for each attempt of a check. An attempt that was given up is repeated at once,
/// which is when the scrape it gave way to has ended: it then has the time until the
/// next scrape, where the attempt of the next check might meet that scrape again, ten
/// seconds later and as early in it. The last attempt is given as long as it can take,
/// so that scrapes which follow each other closely cannot keep renewed files from being
/// used for good; a scrape that meets that attempt waits for it.
const SCRAPE_PATIENCE: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(1),
    VERIFY_TIMEOUT.saturating_add(GOODBYE_TIMEOUT),
];

/// How long startup waits for the file system to say what the TLS parameters name.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the verifying connection may take to open.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the verifying connection may take to say goodbye. After that its socket is
/// closed without one.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(1);

/// The most a TLS file may hold. A bundle of every public authority is a few hundred
/// kilobytes; a file beyond this is not one, and is not read into memory.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// `ER_TOO_MANY_USER_CONNECTIONS`: the account has `max_user_connections` sessions.
const ER_TOO_MANY_USER_CONNECTIONS: u16 = 1203;

/// `ER_USER_LIMIT_REACHED`: the account has its own `MAX_USER_CONNECTIONS` sessions.
const ER_USER_LIMIT_REACHED: u16 = 1226;

/// What the TLS files contained: one hash per file. Only equality matters, so a 64-bit
/// hash is enough.
type Fingerprint = Vec<u64>;

/// The contents of the TLS files, in the order of the files, or why they cannot be read.
type Contents = Result<Vec<Vec<u8>>, String>;

/// A TLS parameter of the DSN that names a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TlsFile {
    Ca,
    ClientCert,
    ClientKey,
}

impl TlsFile {
    const fn parameter(self) -> &'static str {
        match self {
            Self::Ca => "ssl-ca",
            Self::ClientCert => "ssl-cert",
            Self::ClientKey => "ssl-key",
        }
    }

    fn inline(self, options: MySqlConnectOptions, pem: Vec<u8>) -> MySqlConnectOptions {
        match self {
            Self::Ca => options.ssl_ca_from_pem(pem),
            Self::ClientCert => options.ssl_client_cert_from_pem(pem),
            Self::ClientKey => options.ssl_client_key_from_pem(pem),
        }
    }
}

/// The running task of [`watch_tls_files`]. Dropping it stops the task.
pub struct Watch(JoinHandle<()>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Refuses a TLS parameter that names something other than a regular file.
///
/// Call it before the first connection is opened: `SQLx` would read the path then, and
/// reading a FIFO blocks a thread that the runtime waits for when the process exits. A
/// file that does not exist is accepted; it may still arrive. The check runs in a
/// thread of its own and is skipped when the file system does not answer in time.
///
/// It catches a parameter that is wrong, once: what the path names a moment later, when
/// `SQLx` reads it for the first connection, is not checked again, and a file system that
/// does not answer here will not answer `SQLx` either. That first read is `SQLx`'s, as
/// it was before this module existed. From the first verified check on, `SQLx` reads no
/// path at all.
///
/// # Errors
///
/// Returns an error that names the parameter if it is a directory, a FIFO, a socket
/// or a device.
pub async fn preflight(dsn: &SecretString) -> Result<()> {
    let files = watched(dsn);
    if files.is_empty() {
        return Ok(());
    }
    let (sender, receiver) = oneshot::channel();
    let started = std::thread::Builder::new()
        .name("tls-files".to_string())
        .spawn(move || {
            let special = files.into_iter().find(|(_, path)| {
                std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_file())
            });
            let _ = sender.send(special);
        });
    if started.is_err() {
        return Ok(());
    }
    if let Ok(Ok(Some((file, path)))) = timeout(PREFLIGHT_TIMEOUT, receiver).await {
        bail!(
            "{} names {}, which is not a regular file",
            file.parameter(),
            shown(&path)
        );
    }
    Ok(())
}

/// Starts the task that puts renewed TLS files into use.
///
/// Returns `None` when there is nothing to watch: the DSN names no TLS file that `SQLx`
/// reads with its `ssl-mode`. Call it after the base connect options are set, because
/// the task replaces them. The first check runs at once; until it has installed
/// options, `SQLx` reads the files itself, as it does without this task.
///
/// `sessions` is the lock a scrape holds while it collects
/// (`CollectorRegistry::session_lock`): the verifying connection is opened under it.
pub fn watch_tls_files(
    dsn: &SecretString,
    pool: MySqlPool,
    sessions: Arc<SessionLock>,
) -> Option<Watch> {
    let files = watched(dsn);
    if files.is_empty() {
        return None;
    }
    let mut watcher = Watcher::new(dsn.clone(), files, sessions);
    Some(Watch(tokio::spawn(async move {
        let mut ticks = interval(CHECK_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            watcher.check_tls_files(&pool).await;
        }
    })))
}

/// The TLS files of `dsn` that `SQLx` reads with the DSN's `ssl-mode`.
fn watched(dsn: &SecretString) -> Vec<(TlsFile, PathBuf)> {
    let Ok(options) = MySqlConnectOptions::from_str(dsn.expose_secret()) else {
        return Vec::new();
    };
    let mode = options.get_ssl_mode();
    tls_files(dsn.expose_secret())
        .into_iter()
        .filter(|(file, _)| read_by_sqlx(mode, *file))
        .collect()
}

/// Whether `SQLx` reads `file` with this `ssl-mode`.
///
/// It does not attempt TLS with `DISABLED`, and it reads the CA only when it verifies
/// the server (`VERIFY_CA`, `VERIFY_IDENTITY`). A file it does not read is not watched,
/// and may be anything, as before.
fn read_by_sqlx(mode: MySqlSslMode, file: TlsFile) -> bool {
    match mode {
        MySqlSslMode::Disabled => false,
        MySqlSslMode::Preferred | MySqlSslMode::Required => file != TlsFile::Ca,
        MySqlSslMode::VerifyCa | MySqlSslMode::VerifyIdentity => true,
    }
}

/// A path for a log line. `SQLx` takes any value of these parameters as a path, so a
/// value that is PEM text pasted in by mistake, possibly a key, must not be printed.
fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    if text.contains("-----") || text.contains('\n') {
        "a value that is not a path".to_string()
    } else {
        text
    }
}

/// The outcome of one check.
enum Step {
    /// The files are the ones behind the options in use.
    Unchanged,
    /// The files changed and these options, built from them, opened a connection.
    Renewed(Box<MySqlConnectOptions>),
    /// The files differ, but they cannot be used (yet); the options in use stay.
    Kept(String),
}

struct Watcher {
    dsn: SecretString,
    files: Vec<(TlsFile, PathBuf)>,
    /// The contents behind the options in use, once a check has installed options.
    installed: Option<Fingerprint>,
    /// A read that did not finish within `READ_TIMEOUT`.
    reading: Option<oneshot::Receiver<Contents>>,
    /// Why the last check kept the options, so that the same reason is logged once.
    problem: Option<String>,
    /// Held by a scrape while it collects, and by the verifying connection.
    sessions: Arc<SessionLock>,
}

impl Watcher {
    const fn new(
        dsn: SecretString,
        files: Vec<(TlsFile, PathBuf)>,
        sessions: Arc<SessionLock>,
    ) -> Self {
        Self {
            dsn,
            files,
            installed: None,
            reading: None,
            problem: None,
            sessions,
        }
    }

    fn parameters(&self) -> Vec<&'static str> {
        self.files
            .iter()
            .map(|(file, _)| file.parameter())
            .collect()
    }

    async fn check_tls_files(&mut self, pool: &MySqlPool) {
        let first = self.installed.is_none();
        let sessions = Arc::clone(&self.sessions);
        let verify = |options: MySqlConnectOptions| async move {
            let open = || opens_a_connection(options.clone());
            while_no_scrape_runs(&sessions, &SCRAPE_PATIENCE, open).await
        };
        match self.renewal_step(verify).await {
            Step::Unchanged => self.problem = None,
            Step::Renewed(options) => {
                // One value for both, so the pool and the per-database connections share
                // one connector. It is the one the verifying connection built, except
                // with `PREFERRED`: that connection used `REQUIRED`, and `SQLx` builds
                // the connector again from the same bytes on the first TLS connection.
                replace_base_connect_options((*options).clone());
                pool.set_connect_options(*options);
                self.problem = None;
                if first {
                    debug!(files = ?self.parameters(), "TLS files verified");
                } else {
                    info!(
                        files = ?self.parameters(),
                        "TLS files changed; new MariaDB connections use them"
                    );
                }
            }
            Step::Kept(reason) => {
                if self.problem.as_deref() != Some(reason.as_str()) {
                    if first {
                        warn!(
                            files = ?self.parameters(),
                            %reason,
                            "TLS files are not verified yet"
                        );
                    } else {
                        // An error, so that it shows at the default verbosity: a
                        // rotation that is not picked up ends in an outage later.
                        error!(
                            files = ?self.parameters(),
                            %reason,
                            "changed TLS files are not in use; keeping the previous ones"
                        );
                    }
                    self.problem = Some(reason);
                }
            }
        }
    }

    /// Compares the files with the installed ones and verifies changed ones with
    /// `verify`, which must open a connection with the options it is given.
    async fn renewal_step<V, F>(&mut self, verify: V) -> Step
    where
        V: FnOnce(MySqlConnectOptions) -> F,
        F: Future<Output = Result<()>>,
    {
        let contents = match self.read_tls_files().await {
            Ok(contents) => contents,
            Err(reason) => return Step::Kept(reason),
        };
        let current: Fingerprint = contents.iter().map(|bytes| hash(bytes)).collect();
        if self.installed.as_ref() == Some(&current) {
            return Step::Unchanged;
        }

        let candidate = match self.options(contents) {
            Ok(candidate) => candidate,
            Err(error) => return Step::Kept(format!("{error:#}")),
        };
        // The clone shares the candidate's connector cache, so the connector this
        // connection builds is the one the candidate carries afterwards. With
        // `PREFERRED` the verifier changes the mode, which gives it a cache of its own;
        // the candidate still holds the verified bytes and reads no file.
        if let Err(error) = verify(candidate.clone()).await {
            return Step::Kept(format!("they could not be verified: {error:#}"));
        }

        self.installed = Some(current);
        Step::Renewed(Box::new(candidate))
    }

    /// Connect options built from the DSN again, with `contents` in place of the files.
    fn options(&self, contents: Vec<Vec<u8>>) -> Result<MySqlConnectOptions> {
        let mut options = MySqlConnectOptions::from_str(self.dsn.expose_secret())
            .map_err(|_| anyhow!("the DSN can no longer be parsed"))?;
        for ((file, _), pem) in self.files.iter().zip(contents) {
            options = file.inline(options, pem);
        }
        Ok(options)
    }

    async fn read_tls_files(&mut self) -> Contents {
        let mut reading = match self.reading.take() {
            Some(reading) => reading,
            None => start_reading(self.files.clone())?,
        };
        match timeout(READ_TIMEOUT, &mut reading).await {
            Ok(Ok(contents)) => contents,
            Ok(Err(_)) => Err("reading the TLS files was interrupted".to_string()),
            Err(_) => {
                self.reading = Some(reading);
                Err(format!(
                    "reading the TLS files takes longer than {READ_TIMEOUT:?}"
                ))
            }
        }
    }
}

/// Reads the files in a thread of its own. A read that blocks would otherwise occupy
/// the runtime's blocking pool, which the runtime waits for when the process exits.
fn start_reading(files: Vec<(TlsFile, PathBuf)>) -> Result<oneshot::Receiver<Contents>, String> {
    let (sender, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("tls-files".to_string())
        .spawn(move || {
            // Nobody is waiting any more when the watcher was stopped.
            let _ = sender.send(read_all(&files));
        })
        .map_err(|error| format!("cannot start a thread to read the TLS files: {error}"))?;
    Ok(receiver)
}

fn read_all(files: &[(TlsFile, PathBuf)]) -> Contents {
    files
        .iter()
        .map(|(file, path)| read_regular_file(*file, path))
        .collect()
}

/// The contents of `path`, if it is a regular file of a plausible size.
///
/// The file is opened first and then asked what it is, so that the answer is about what
/// is read and not about what the path named a moment before. It is opened without
/// waiting: opening a FIFO otherwise blocks until somebody writes to it. A FIFO or a
/// device would block the read, or never end it, and is not read at all.
fn read_regular_file(file: TlsFile, path: &Path) -> Result<Vec<u8>, String> {
    let unreadable =
        |error: std::io::Error| format!("cannot read the {} file: {error}", file.parameter());
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let opened = options.open(path).map_err(unreadable)?;
    let metadata = opened.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(format!(
            "the {} file is not a regular file",
            file.parameter()
        ));
    }
    let too_large = || {
        format!(
            "the {} file is larger than {MAX_FILE_BYTES} bytes",
            file.parameter()
        )
    };
    if metadata.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    // One byte more than allowed, to notice a file that grew since it was asked.
    let mut contents = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(opened, MAX_FILE_BYTES + 1),
        &mut contents,
    )
    .map_err(unreadable)?;
    if contents.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    Ok(contents)
}

/// Runs `verify`, which opens a connection outside the pool, while no scrape collects.
///
/// A scrape is when the pool opens its sessions. With the lock held, the connection
/// meets only the sessions that are there already: it fits beside them, or the server
/// refuses it and not a collector's. A scrape that has waited `patience` ends the
/// attempt: the files stay unverified until the next check. `/health` takes a session of
/// the pool without this lock; it needs one, which is there unless the pool is empty.
async fn while_no_scrape_runs<F, Fut>(
    sessions: &SessionLock,
    patience: &[Duration],
    verify: F,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    for patience in patience {
        // After an attempt that was given up, this waits for the scrape that ended it.
        if let Some(result) = sessions.outside_a_scrape(*patience, verify()).await {
            return result;
        }
    }
    Err(anyhow!(
        "connecting was given up {} times, each time for a scrape that had waited for it",
        patience.len()
    ))
}

/// Opens one connection that uses TLS and closes it again.
async fn opens_a_connection(options: MySqlConnectOptions) -> Result<()> {
    let options = requiring_tls(options);
    match timeout(VERIFY_TIMEOUT, MySqlConnection::connect_with(&options)).await {
        Err(_) => Err(anyhow!("connecting took longer than {VERIFY_TIMEOUT:?}")),
        Ok(Ok(connection)) => {
            // The handshake is what was asked; a close that fails says nothing about the
            // files. Once the server has the goodbye the session no longer counts for
            // the account: of 400 connections opened right after the one before had said
            // goodbye, to an account that may have one, none was refused (11.8).
            let _ = timeout(GOODBYE_TIMEOUT, connection.close()).await;
            Ok(())
        }
        Ok(Err(error)) if refused_for_the_limit_only(mysql_error_number(&error)) => {
            debug!("the account is at its connection limit; the TLS files were accepted");
            Ok(())
        }
        Ok(Err(error)) => Err(anyhow!(printable(&error))),
    }
}

/// Whether a server that answered with error `number` accepted the TLS files.
///
/// The pool holds up to three sessions and the documented account may have three, so the
/// verifying connection is often one too many. The server says so only after everything
/// the files are for. Measured on 11.4 and 11.8 with an account that requires a client
/// certificate (`REQUIRE X509`) and is at its limit:
///
/// - with the right certificate and password: 1226, or 1203 where the limit is the
///   server's `max_user_connections`;
/// - without a certificate, or with a wrong password: 1045, access denied;
/// - with a certificate of another authority: no answer, the handshake fails.
///
/// And the verifying connection requires TLS, so an answer of the server that comes
/// after the handshake request has been through the handshake, with the CA file
/// verifying the server where the mode asks for it. `Too many connections` (1040) is not
/// such an answer: the server sends it in place of its greeting, before any TLS.
///
/// This was measured against `MariaDB` itself. A proxy in front of it that answers with
/// one of these numbers for a limit of its own does so after the same handshake, which
/// is where the CA and the form of the certificate and key are checked; whether it has
/// looked at the client's certificate by then is the proxy's matter, as it is for a
/// connection the proxy accepts.
fn refused_for_the_limit_only(number: Option<u16>) -> bool {
    matches!(
        number,
        Some(ER_TOO_MANY_USER_CONNECTIONS | ER_USER_LIMIT_REACHED)
    )
}

/// The options to verify `options` with.
///
/// With `PREFERRED`, `SQLx` continues in plain text when the server has no TLS, and then
/// never looked at the files. The verifying connection therefore uses `REQUIRED`, which
/// builds the same connector from the same bytes and fails without a handshake. The
/// other modes that read files already fail without a handshake.
fn requiring_tls(options: MySqlConnectOptions) -> MySqlConnectOptions {
    if matches!(options.get_ssl_mode(), MySqlSslMode::Preferred) {
        options.ssl_mode(MySqlSslMode::Required)
    } else {
        options
    }
}

/// A connection error for a log line: no file contents, and one line.
fn printable(error: &sqlx::Error) -> String {
    printable_connect_error(error)
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

/// The files the DSN's TLS parameters name, in both spellings `SQLx` accepts. Of a
/// parameter given twice the last one counts, as in `SQLx`, which takes any value as a
/// path whatever it looks like. `SQLx` has no fallback in the environment for these.
fn tls_files(dsn: &str) -> Vec<(TlsFile, PathBuf)> {
    let (mut ca, mut cert, mut key) = (None, None, None);
    if let Ok(url) = Url::parse(dsn) {
        for (name, value) in url.query_pairs() {
            match name.as_ref() {
                "sslca" | "ssl-ca" => ca = Some(value.into_owned()),
                "sslcert" | "ssl-cert" => cert = Some(value.into_owned()),
                "sslkey" | "ssl-key" => key = Some(value.into_owned()),
                _ => {}
            }
        }
    }

    [
        (TlsFile::Ca, ca),
        (TlsFile::ClientCert, cert),
        (TlsFile::ClientKey, key),
    ]
    .into_iter()
    .filter_map(|(file, value)| {
        let value = value.filter(|value| !value.is_empty())?;
        Some((file, PathBuf::from(value)))
    })
    .collect()
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::ConnectOptions;
    use std::{
        cell::Cell,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use ulid::Ulid;

    /// A directory of its own for one test, removed with it.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Result<Self> {
            let dir = std::env::temp_dir().join(format!(
                "mariadb-exporter-tls-{}",
                Ulid::generate().to_string().to_ascii_lowercase()
            ));
            std::fs::create_dir(&dir)?;
            Ok(Self(dir))
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// The three files, with contents that tell which file and which version.
        fn files(&self) -> Result<(PathBuf, PathBuf, PathBuf)> {
            let (ca, cert, key) = (
                self.0.join("ca.crt"),
                self.0.join("tls.crt"),
                self.0.join("tls.key"),
            );
            std::fs::write(&ca, "ca-one")?;
            std::fs::write(&cert, "certificate-one")?;
            std::fs::write(&key, "key-one")?;
            Ok((ca, cert, key))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn paths(dsn: &str) -> Vec<String> {
        tls_files(dsn)
            .into_iter()
            .map(|(_, path)| path.display().to_string())
            .collect()
    }

    #[test]
    fn dsn_parameters_name_the_tls_files() {
        assert_eq!(
            paths(
                "mysql://u@h/db?ssl-mode=VERIFY_IDENTITY&ssl-ca=/tls/ca.crt&ssl-cert=/tls/tls.crt&ssl-key=/tls/tls.key"
            ),
            ["/tls/ca.crt", "/tls/tls.crt", "/tls/tls.key"]
        );
        // The other spelling SQLx accepts, and percent-encoding.
        assert_eq!(
            paths("mysql://u@h/db?sslca=%2Ftls%2Fca%20bundle.crt&sslcert=c.crt&sslkey=k.key"),
            ["/tls/ca bundle.crt", "c.crt", "k.key"]
        );
        // Given twice, the last one counts, as in SQLx.
        assert_eq!(
            paths("mysql://u@h/db?ssl-ca=/first.crt&sslca=/last.crt"),
            ["/last.crt"]
        );
        assert_eq!(
            paths("mysql://u@h/db?ssl-mode=REQUIRED&ssl-ca="),
            Vec::<String>::new()
        );
        assert_eq!(paths("not a url"), Vec::<String>::new());
    }

    #[test]
    fn only_files_that_sqlx_reads_with_the_ssl_mode_are_watched() {
        let watched = |mode: &str| -> Vec<&'static str> {
            let dsn = SecretString::from(format!(
                "mysql://u@h/db?ssl-mode={mode}&ssl-ca=/tls/ca.crt&ssl-cert=/tls/tls.crt&ssl-key=/tls/tls.key"
            ));
            watched(&dsn)
                .into_iter()
                .map(|(file, _)| file.parameter())
                .collect()
        };
        assert_eq!(watched("DISABLED"), Vec::<&str>::new());
        // The server is not verified, so the CA is never read.
        for mode in ["PREFERRED", "REQUIRED", "required"] {
            assert_eq!(watched(mode), ["ssl-cert", "ssl-key"], "ssl-mode={mode}");
        }
        for mode in ["VERIFY_CA", "VERIFY_IDENTITY"] {
            assert_eq!(
                watched(mode),
                ["ssl-ca", "ssl-cert", "ssl-key"],
                "ssl-mode={mode}"
            );
        }
        // Without a mode SQLx prefers TLS.
        let dsn = SecretString::from("mysql://u@h/db?ssl-ca=/tls/ca.crt&ssl-key=/tls/tls.key");
        assert_eq!(
            super::watched(&dsn)
                .into_iter()
                .map(|(file, _)| file.parameter())
                .collect::<Vec<_>>(),
            ["ssl-key"]
        );
    }

    fn watcher(ca: &Path, cert: &Path, key: &Path) -> Watcher {
        let dsn = format!(
            "mysql://probe@db.example:3307/app?ssl-mode=VERIFY_IDENTITY&ssl-ca={}&ssl-cert={}&ssl-key={}",
            ca.display(),
            cert.display(),
            key.display()
        );
        let files = tls_files(&dsn);
        Watcher::new(SecretString::from(dsn), files, Arc::default())
    }

    /// One check whose verifying connection succeeds or fails as told; `verified`
    /// counts the connections it would have opened.
    async fn step(watcher: &mut Watcher, connects: bool, verified: &AtomicUsize) -> Step {
        watcher
            .renewal_step(|_options| async move {
                verified.fetch_add(1, Ordering::Relaxed);
                if connects {
                    Ok(())
                } else {
                    Err(anyhow!("invalid peer certificate"))
                }
            })
            .await
    }

    #[tokio::test]
    async fn the_first_check_and_every_change_are_verified_before_use() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);
        let verified = AtomicUsize::new(0);

        // Nothing is taken on trust at startup either.
        let Step::Renewed(options) = step(&mut watcher, true, &verified).await else {
            anyhow::bail!("the first check installs verified options");
        };
        assert_eq!(options.get_host(), "db.example");
        assert_eq!(options.get_port(), 3307);
        assert_eq!(options.get_username(), "probe");
        assert_eq!(options.get_database(), Some("app"));
        assert!(matches!(
            options.get_ssl_mode(),
            MySqlSslMode::VerifyIdentity
        ));
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Unchanged
        ));
        assert_eq!(verified.load(Ordering::Relaxed), 1);

        std::fs::write(&ca, "ca-two")?;
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Unchanged
        ));
        // Same bytes written again, as a secret mount does on every sync: no change,
        // so the connector in use is kept and no connection is opened.
        std::fs::write(&ca, "ca-two")?;
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Unchanged
        ));
        assert_eq!(verified.load(Ordering::Relaxed), 2);

        // The client's certificate and its key are renewed like the CA.
        std::fs::write(&cert, "certificate-two")?;
        std::fs::write(&key, "key-two")?;
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));
        assert_eq!(verified.load(Ordering::Relaxed), 3);
        Ok(())
    }

    #[tokio::test]
    async fn files_that_cannot_open_a_connection_do_not_replace_working_ones() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);
        let verified = AtomicUsize::new(0);
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));

        // A wrong CA, or a certificate whose key has not arrived yet.
        std::fs::write(&ca, "a ca the server's certificate does not chain to")?;
        for _ in 0..2 {
            let Step::Kept(reason) = step(&mut watcher, false, &verified).await else {
                anyhow::bail!("files that fail to connect are not installed");
            };
            assert!(reason.contains("invalid peer certificate"), "{reason}");
        }
        assert_eq!(
            verified.load(Ordering::Relaxed),
            3,
            "it is tried again on every check"
        );

        // Back to the installed contents: nothing to do, and nothing to verify.
        std::fs::write(&ca, "ca-one")?;
        assert!(matches!(
            step(&mut watcher, false, &verified).await,
            Step::Unchanged
        ));
        assert_eq!(verified.load(Ordering::Relaxed), 3);

        // The same files are installed as soon as they do connect.
        std::fs::write(&ca, "ca-two")?;
        assert!(matches!(
            step(&mut watcher, false, &verified).await,
            Step::Kept(_)
        ));
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_keeps_the_options_and_opens_no_connection() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);
        let verified = AtomicUsize::new(0);
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));

        // What a rename in two steps, or a mount that is being replaced, looks like.
        std::fs::remove_file(&cert)?;
        let Step::Kept(reason) = step(&mut watcher, true, &verified).await else {
            anyhow::bail!("a missing file is not a renewal");
        };
        // The parameter is named; the path, which is whatever the DSN holds, is not.
        assert!(
            reason.starts_with("cannot read the ssl-cert file: "),
            "{reason}"
        );
        assert!(!reason.contains("tls.crt"), "{reason}");
        assert_eq!(verified.load(Ordering::Relaxed), 1);

        std::fs::write(&cert, "certificate-one")?;
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Unchanged
        ));

        // Something that is not a regular file is not opened at all.
        std::fs::remove_file(&key)?;
        std::fs::create_dir(&key)?;
        let Step::Kept(reason) = step(&mut watcher, true, &verified).await else {
            anyhow::bail!("a directory is not a key");
        };
        assert_eq!(reason, "the ssl-key file is not a regular file");
        assert_eq!(verified.load(Ordering::Relaxed), 1);
        Ok(())
    }

    /// What a FIFO or an oversized file would do to the reading thread: block it until
    /// somebody writes, or fill the memory. Neither is read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_or_an_oversized_file_is_not_read() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);
        let verified = AtomicUsize::new(0);
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));

        // Nobody writes to this one: opening it the plain way would wait for that.
        std::fs::remove_file(&key)?;
        let fifo = std::ffi::CString::new(key.display().to_string())?;
        // SAFETY: `fifo` is a NUL-terminated path that lives through the call.
        #[allow(unsafe_code)]
        let made = unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) };
        anyhow::ensure!(made == 0, "mkfifo failed");
        let Step::Kept(reason) = step(&mut watcher, true, &verified).await else {
            anyhow::bail!("a FIFO is not a key");
        };
        assert_eq!(reason, "the ssl-key file is not a regular file");

        std::fs::remove_file(&key)?;
        std::fs::write(&key, "key-one")?;
        let oversized = std::fs::File::create(&ca)?;
        oversized.set_len(MAX_FILE_BYTES + 1)?;
        let Step::Kept(reason) = step(&mut watcher, true, &verified).await else {
            anyhow::bail!("a file of that size is not a CA bundle");
        };
        assert_eq!(
            reason,
            format!("the ssl-ca file is larger than {MAX_FILE_BYTES} bytes")
        );
        assert_eq!(verified.load(Ordering::Relaxed), 1);

        // As large as allowed is read.
        oversized.set_len(MAX_FILE_BYTES)?;
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));
        Ok(())
    }

    /// The verifying connection is not opened while a scrape opens the pool's sessions.
    #[tokio::test]
    async fn the_verifying_connection_waits_for_a_scrape_to_end() -> Result<()> {
        let sessions = Arc::new(SessionLock::default());
        let opened = Arc::new(AtomicUsize::new(0));
        let scrape = sessions.for_a_scrape().await;

        let (lock, counting) = (Arc::clone(&sessions), Arc::clone(&opened));
        let mut verifying = tokio::spawn(async move {
            let verify = || async {
                counting.fetch_add(1, Ordering::Relaxed);
                Ok(())
            };
            while_no_scrape_runs(&lock, &SCRAPE_PATIENCE, verify).await
        });
        assert!(
            timeout(Duration::from_millis(200), &mut verifying)
                .await
                .is_err(),
            "the connection was opened during the scrape"
        );
        assert_eq!(opened.load(Ordering::Relaxed), 0);

        drop(scrape);
        timeout(Duration::from_secs(5), verifying).await???;
        assert_eq!(opened.load(Ordering::Relaxed), 1);
        Ok(())
    }

    /// Files that a slow server could not confirm before a scrape needed the sessions
    /// are not in use, and are tried again: the attempt that was given up counts as one
    /// that failed.
    #[tokio::test]
    async fn files_whose_verification_gave_way_to_a_scrape_are_tried_again() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);
        let sessions = Arc::clone(&watcher.sessions);

        let lock = Arc::clone(&sessions);
        let never = move |_| async move {
            let patience = [Duration::from_millis(100)];
            while_no_scrape_runs(&lock, &patience, std::future::pending).await
        };
        let slow = tokio::spawn(async move {
            let outcome = watcher.renewal_step(never).await;
            (watcher, outcome)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let scrape = timeout(Duration::from_secs(5), sessions.for_a_scrape()).await?;
        let (mut watcher, outcome) = slow.await?;
        let Step::Kept(reason) = outcome else {
            anyhow::bail!("files that were not verified are in use");
        };
        assert_eq!(
            reason,
            "they could not be verified: connecting was given up 1 times, each time for a \
             scrape that had waited for it"
        );
        assert!(watcher.installed.is_none());
        drop(scrape);

        let verified = AtomicUsize::new(0);
        assert!(matches!(
            step(&mut watcher, true, &verified).await,
            Step::Renewed(_)
        ));
        Ok(())
    }

    /// Scrapes at the pace of `scrapes`, each 500 ms after `began` and its multiples, each
    /// holding the sessions for `length`. Returns how long each waited for them.
    fn scraping(
        sessions: &Arc<SessionLock>,
        every: Duration,
        length: Duration,
    ) -> tokio::task::JoinHandle<Vec<Duration>> {
        let sessions = Arc::clone(sessions);
        tokio::spawn(async move {
            let mut waited = Vec::new();
            let mut next = tokio::time::Instant::now() + Duration::from_millis(500);
            for _ in 0..6 {
                tokio::time::sleep_until(next).await;
                let asked = tokio::time::Instant::now();
                let scrape = sessions.for_a_scrape().await;
                waited.push(asked.elapsed());
                tokio::time::sleep(length).await;
                drop(scrape);
                next = (next + every).max(tokio::time::Instant::now());
            }
            waited
        })
    }

    /// A check every ten seconds and a scrape every ten seconds meet at the same point
    /// each time. A server that needs three seconds for a handshake must not lose every
    /// attempt to the scrape that comes half a second into it: renewed files would never
    /// be used, and the old certificate expires.
    #[tokio::test(start_paused = true)]
    async fn a_scrape_at_the_pace_of_the_checks_does_not_keep_the_files_from_being_tried()
    -> Result<()> {
        let sessions = Arc::new(SessionLock::default());
        let scrapes = scraping(&sessions, CHECK_INTERVAL, Duration::from_millis(200));

        let began = tokio::time::Instant::now();
        let attempts = AtomicUsize::new(0);
        let handshake = || async {
            attempts.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(())
        };
        while_no_scrape_runs(&sessions, &SCRAPE_PATIENCE, handshake).await?;

        // Given up at 1.5 s for the scrape that came at 0.5 s, begun again when that
        // scrape ended at 1.7 s, and done three seconds later, long before the next.
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert_eq!(began.elapsed(), Duration::from_millis(4700));
        let waited = scrapes.await?;
        assert_eq!(waited.first(), Some(&Duration::from_secs(1)));
        assert!(waited.iter().skip(1).all(Duration::is_zero), "{waited:?}");
        Ok(())
    }

    /// Scrapes that leave no room between them: the last attempt is not given up, and
    /// the scrape that meets it waits. No scrape waits longer than that attempt takes.
    #[tokio::test(start_paused = true)]
    async fn scrapes_without_a_pause_do_not_keep_the_files_from_being_tried() -> Result<()> {
        let sessions = Arc::new(SessionLock::default());
        let scrapes = scraping(&sessions, Duration::ZERO, Duration::from_secs(2));

        let attempts = AtomicUsize::new(0);
        let handshake = || async {
            attempts.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(())
        };
        while_no_scrape_runs(&sessions, &SCRAPE_PATIENCE, handshake).await?;

        assert_eq!(attempts.load(Ordering::Relaxed), SCRAPE_PATIENCE.len());
        let waited = scrapes.await?;
        assert_eq!(
            waited.get(..3),
            Some(
                [
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                    Duration::from_secs(3)
                ]
                .as_slice()
            ),
            "{waited:?}"
        );
        Ok(())
    }

    /// The options must carry what was compared. `SQLx` reading the files again later
    /// could see other contents than the ones recorded as in use.
    #[tokio::test]
    async fn options_hold_the_bytes_that_were_compared_and_no_path() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);
        let verified = AtomicUsize::new(0);

        let Step::Renewed(options) = step(&mut watcher, true, &verified).await else {
            anyhow::bail!("the first check installs verified options");
        };
        // The files change right after they were read; the options are not affected.
        std::fs::write(&ca, "ca-two")?;
        std::fs::write(&key, "key-two")?;
        let url = options.to_url_lossy();
        let parameter = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        assert_eq!(parameter("ssl-ca").as_deref(), Some("ca-one"));
        assert_eq!(parameter("ssl-cert").as_deref(), Some("certificate-one"));
        assert_eq!(parameter("ssl-key").as_deref(), Some("key-one"));
        for name in ["ca.crt", "tls.crt", "tls.key"] {
            assert!(!url.as_str().contains(name), "no path is left to read");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_parameter_that_names_no_regular_file_is_refused_at_startup() -> Result<()> {
        let dir = TempDir::new()?;
        let dsn = |mode: &str, parameter: &str, path: &Path| {
            SecretString::from(format!(
                "mysql://u@localhost:1/db?ssl-mode={mode}&{parameter}={}",
                path.display()
            ))
        };

        let Err(error) = preflight(&dsn("VERIFY_IDENTITY", "ssl-ca", dir.path())).await else {
            anyhow::bail!("a directory cannot be a CA file");
        };
        let message = error.to_string();
        assert!(message.starts_with("ssl-ca names "), "{message}");
        assert!(
            message.ends_with("which is not a regular file"),
            "{message}"
        );
        assert!(
            preflight(&dsn("REQUIRED", "sslkey", dir.path()))
                .await
                .is_err()
        );

        // A file that does not exist yet may still arrive.
        preflight(&dsn(
            "VERIFY_IDENTITY",
            "ssl-ca",
            &dir.path().join("ca.crt"),
        ))
        .await?;
        // What SQLx does not read with the mode may be anything, as before.
        preflight(&dsn("DISABLED", "ssl-ca", dir.path())).await?;
        preflight(&dsn("REQUIRED", "ssl-ca", Path::new("/dev/null"))).await?;
        Ok(())
    }

    #[test]
    fn connection_errors_are_printed_on_one_line_without_file_contents() {
        let quoted = sqlx::Error::Configuration(
            "illegal section start: [45, 45, 45, 45, 45, 66, 69, 71, 73, 78]".into(),
        );
        assert_eq!(
            printable(&quoted),
            "a TLS certificate or key cannot be parsed as PEM"
        );
        let plain = sqlx::Error::Tls("invalid peer certificate: UnknownIssuer".into());
        assert!(printable(&plain).contains("UnknownIssuer"));
        let long = sqlx::Error::Protocol(format!("first line\n{}", "x".repeat(1000)));
        assert!(printable(&long).ends_with("first line"));
    }

    #[test]
    fn files_are_verified_over_tls_whatever_the_ssl_mode_allows() -> Result<()> {
        for (mode, verified_with) in [
            ("PREFERRED", "Required"),
            ("REQUIRED", "Required"),
            ("VERIFY_CA", "VerifyCa"),
            ("VERIFY_IDENTITY", "VerifyIdentity"),
        ] {
            let options =
                MySqlConnectOptions::from_str(&format!("mysql://u@h/db?ssl-mode={mode}"))?
                    .ssl_client_cert_from_pem("certificate")
                    .ssl_client_key_from_pem("key");
            let verifying = requiring_tls(options);
            assert_eq!(
                format!("{:?}", verifying.get_ssl_mode()),
                verified_with,
                "ssl-mode={mode}"
            );
            // The files' contents are the ones that will be installed.
            let url = verifying.to_url_lossy();
            assert!(url.as_str().contains("ssl-cert=certificate"), "{url}");
            assert!(url.as_str().contains("ssl-key=key"), "{url}");
        }
        Ok(())
    }

    #[test]
    fn only_a_refusal_for_the_accounts_limit_counts_as_verified() {
        // The account has its three sessions; the server said so after the handshake
        // and after it had checked the certificate and the password.
        assert!(refused_for_the_limit_only(Some(1226)));
        assert!(refused_for_the_limit_only(Some(1203)));
        // Too many connections (before any TLS), access denied, host not allowed, and
        // an error that is not the server's.
        for number in [Some(1040), Some(1045), Some(1130), Some(1044), None] {
            assert!(!refused_for_the_limit_only(number), "{number:?}");
        }
    }

    #[test]
    fn a_value_that_is_not_a_path_is_not_printed() {
        assert_eq!(shown(Path::new("/tls/tls.key")), "/tls/tls.key");
        for secret in [
            "-----BEGIN PRIVATE KEY-----MIIEvQ-----END PRIVATE KEY-----",
            "MIIEvQ\nIBADAN",
        ] {
            assert_eq!(shown(Path::new(secret)), "a value that is not a path");
        }
    }

    #[tokio::test]
    async fn the_verifying_connection_gets_the_options_that_are_installed() -> Result<()> {
        let dir = TempDir::new()?;
        let (ca, cert, key) = dir.files()?;
        let mut watcher = watcher(&ca, &cert, &key);

        let seen = Cell::new(None);
        let step = watcher
            .renewal_step(|options| {
                seen.set(Some((options.get_host().to_string(), options.get_port())));
                async { Ok(()) }
            })
            .await;
        let Step::Renewed(installed) = step else {
            anyhow::bail!("verified options are installed");
        };
        assert_eq!(
            seen.take(),
            Some((installed.get_host().to_string(), installed.get_port()))
        );
        Ok(())
    }
}
