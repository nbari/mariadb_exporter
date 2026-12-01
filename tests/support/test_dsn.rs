//! The one place a test learns which `MariaDB` it may use.
//!
//! The suite creates and drops users, schemas and tables, so it must only ever run against
//! a disposable local server. Every test that reads `MARIADB_EXPORTER_DSN` takes it from
//! [`test_dsn`], which refuses a DSN that would connect to another machine: someone who
//! exported a production DSN and then ran `cargo test` would otherwise change users there.
//!
//! The check is on where a connection would really go, parsed the way `SQLx` parses it, not
//! on what the DSN text looks like: a DSN can contain the word `localhost` in its database
//! name or options while pointing at another machine.

// Included by the library's unit tests and by several test binaries; each uses a part.
#![allow(dead_code)]
#![allow(clippy::panic)]

use sqlx::mysql::MySqlConnectOptions;
use std::{env, net::IpAddr, str::FromStr};

/// DSN used when `MARIADB_EXPORTER_DSN` is not set.
pub const DEFAULT_TEST_DSN: &str = "mysql://root:root@127.0.0.1:3306/mysql";

/// The one host name `MARIADB_EXPORTER_TEST_ALLOW_NONLOCAL=1` admits besides this
/// machine: the `MariaDB` service of the devcontainer's compose project.
pub const COMPOSE_SERVICE_HOST: &str = "mariadb";

/// Returns the DSN tests connect to.
///
/// # Panics
///
/// Panics when the DSN would connect to another machine. A devcontainer whose `MariaDB`
/// is a trusted, disposable compose sibling opts in to that one service with
/// `MARIADB_EXPORTER_TEST_ALLOW_NONLOCAL=1` (set in `.devcontainer/compose.yaml`); the
/// variable admits the host name `mariadb` and nothing else.
#[must_use]
pub fn test_dsn() -> String {
    // Some unit tests set `MARIADB_EXPORTER_DSN` to a made-up value for a moment with
    // `temp_env`, in this same process. Reading under `temp_env`'s lock sees the real
    // environment, not that value.
    let no_changes: [(&str, Option<&str>); 0] = [];
    let (dsn, allow_nonlocal) = temp_env::with_vars(no_changes, || {
        (
            env::var("MARIADB_EXPORTER_DSN").unwrap_or_else(|_| DEFAULT_TEST_DSN.to_owned()),
            env::var("MARIADB_EXPORTER_TEST_ALLOW_NONLOCAL")
                .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE")),
        )
    });

    if !target_is_allowed(&dsn, allow_nonlocal) {
        eprintln!("WARNING: the test database is not on this machine!");
        eprintln!("DSN: {}", dsn.replace(char::is_alphanumeric, "*"));
        eprintln!("Tests should run against localhost only.");
        eprintln!("Use: just test (handles this automatically)");
        eprintln!("Or:   MARIADB_EXPORTER_DSN='{DEFAULT_TEST_DSN}' cargo test");
        eprintln!(
            "(In a devcontainer, MARIADB_EXPORTER_TEST_ALLOW_NONLOCAL=1 admits the compose service host '{COMPOSE_SERVICE_HOST}' only.)"
        );
        panic!("Refusing to run tests against a remote database. Use localhost.");
    }

    dsn
}

/// Whether the suite may connect to `dsn`: this machine, or, with the devcontainer opt-in,
/// its compose service.
#[must_use]
pub fn target_is_allowed(dsn: &str, allow_nonlocal: bool) -> bool {
    target_is_local(dsn) || (allow_nonlocal && target_is_compose_service(dsn))
}

/// Whether `dsn` names the devcontainer's compose service by host name over TCP.
#[must_use]
pub fn target_is_compose_service(dsn: &str) -> bool {
    MySqlConnectOptions::from_str(dsn).is_ok_and(|options| {
        options.get_socket().is_none() && options.get_host() == COMPOSE_SERVICE_HOST
    })
}

/// Whether a connection made from `dsn` would stay on this machine: a Unix socket, or a
/// TCP host that is `localhost` or a loopback address. A DSN that cannot be parsed is not
/// local.
#[must_use]
pub fn target_is_local(dsn: &str) -> bool {
    let Ok(options) = MySqlConnectOptions::from_str(dsn) else {
        return false;
    };
    if options.get_socket().is_some() {
        return true;
    }
    let host = options.get_host();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_targets_are_allowed() {
        for dsn in [
            "mysql://root:root@127.0.0.1:3306/mysql",
            "mysql://root:root@localhost/mysql",
            "mysql://root@[::1]:3306/mysql",
            "mysql:///mysql?socket=/var/run/mysqld/mysqld.sock&user=exporter",
        ] {
            assert!(target_is_allowed(dsn, false), "{dsn}");
        }
    }

    #[test]
    fn remote_targets_are_refused() {
        for dsn in [
            "mysql://monitor:secret@db.example.com/mysql",
            "mysql://root@10.0.0.5:3306/localhost",
            "mysql://root@mariadb:3306/mysql",
            "not a dsn",
        ] {
            assert!(!target_is_allowed(dsn, false), "{dsn}");
        }
    }

    #[test]
    fn the_opt_in_admits_only_the_compose_service() {
        assert!(target_is_allowed(
            "mysql://root:root@mariadb:3306/mysql",
            true
        ));
        assert!(!target_is_allowed(
            "mysql://root@db.example.com/mysql",
            true
        ));
    }
}
