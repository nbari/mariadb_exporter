//! Env-var parsing for the CLI.
//!
//! This is its own test binary — hence its own process — so mutating the environment here
//! cannot race tests in other binaries. Everything that mutates it stays inside a single
//! `#[test]` so the process can still only race itself. The other tests set variables only
//! for a child process, or build the CLI, which reads the environment (clap looks every
//! `env` binding up when the argument is defined) through `std::env`, as `temp_env` writes
//! it, and assert on names only, never on a value another test may be changing.
mod common;

use mariadb_exporter::cli::commands;
use mariadb_exporter::collectors::default::version::{SERVER_LABEL_ENV, server_label_from_env};
use mariadb_exporter::collectors::system::ProcessMemorySource;

/// `--scrape.timeout-ms` and `--system.process-memory` must honor
/// `MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS` / `MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY`, and an
/// invalid env value must be rejected exactly as an invalid CLI value is.
#[test]
fn cli_reads_scrape_timeout_and_process_memory_from_the_environment() {
    // Unset the other MARIADB_EXPORTER_* inputs so an ambient value cannot break matching.
    temp_env::with_vars(
        [
            ("MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS", Some("2500")),
            ("MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY", Some("pss")),
            ("MARIADB_EXPORTER_PORT", None),
            ("MARIADB_EXPORTER_LISTEN", None),
            ("MARIADB_EXPORTER_EXCLUDE_DATABASES", None),
        ],
        || {
            let matches =
                commands::new().try_get_matches_from(["mariadb_exporter", "--dsn", "mysql://x"]);

            assert_eq!(
                matches
                    .as_ref()
                    .ok()
                    .and_then(|m| m.get_one::<u64>("scrape.timeout-ms"))
                    .copied(),
                Some(2500),
                "MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS must feed --scrape.timeout-ms"
            );
            assert_eq!(
                matches
                    .as_ref()
                    .ok()
                    .and_then(|m| m.get_one::<ProcessMemorySource>("system.process-memory"))
                    .copied(),
                Some(ProcessMemorySource::Pss),
                "MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY must feed --system.process-memory"
            );
        },
    );

    // A zero budget would make every scrape time out; the env spelling must be rejected
    // just as `--scrape.timeout-ms 0` is.
    temp_env::with_vars(
        [
            ("MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS", Some("0")),
            ("MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY", None),
        ],
        || {
            assert!(
                commands::new()
                    .try_get_matches_from(["mariadb_exporter", "--dsn", "mysql://x"])
                    .is_err(),
                "MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS=0 must fail matching"
            );
        },
    );

    // The one variable read outside the CLI. The container-file test below trusts
    // `SERVER_LABEL_ENV` to be a name the exporter reads; this is where that is shown.
    temp_env::with_vars([(SERVER_LABEL_ENV, Some("production-db-01"))], || {
        assert_eq!(
            server_label_from_env().as_deref(),
            Some("production-db-01"),
            "{SERVER_LABEL_ENV} must set the server label"
        );
    });
    temp_env::with_vars([(SERVER_LABEL_ENV, None::<&str>)], || {
        assert_eq!(server_label_from_env(), None);
    });

    // An unknown memory source must be rejected, not silently treated as rss.
    temp_env::with_vars(
        [
            ("MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS", None),
            ("MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY", Some("junk")),
        ],
        || {
            assert!(
                commands::new()
                    .try_get_matches_from(["mariadb_exporter", "--dsn", "mysql://x"])
                    .is_err(),
                "MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY=junk must fail matching"
            );
        },
    );
}

/// Help must name `MARIADB_EXPORTER_DSN` without printing its value: a DSN can embed a
/// password, and help output ends up in terminals, CI logs, and bug reports. Runs the
/// binary, so the variable is set only in the child's environment.
#[test]
fn help_does_not_print_the_dsn_from_the_environment() -> anyhow::Result<()> {
    const SECRET: &str = "s3cr3t-help-probe";
    let dsn = format!("mysql://monitor:{SECRET}@db.invalid:3306/mysql");

    for flag in ["--help", "-h"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_mariadb_exporter"))
            .arg(flag)
            .env("MARIADB_EXPORTER_DSN", &dsn)
            .output()?;

        assert!(output.status.success(), "{flag} should exit successfully");
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !printed.contains(SECRET),
            "{flag} printed the password from MARIADB_EXPORTER_DSN"
        );
        assert!(
            !printed.contains("db.invalid"),
            "{flag} printed the DSN from MARIADB_EXPORTER_DSN"
        );
        assert!(
            printed.contains("MARIADB_EXPORTER_DSN"),
            "{flag} should still name the environment variable"
        );
    }
    Ok(())
}

/// The identifiers in `text`: maximal runs of ASCII letters, digits and `_`.
fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
}

/// The logical lines of a Containerfile, each with whether it is commented out. A line
/// that ends in a backslash continues on the next one, as the Dockerfile parser joins
/// them before it reads an instruction.
fn logical_lines(text: &str) -> Vec<(bool, String)> {
    let mut lines = Vec::new();
    let mut pending: Option<(bool, String)> = None;
    for raw in text.lines() {
        let commented = raw.trim_start().starts_with('#');
        let uncommented = raw.trim_start().trim_start_matches('#');
        let line = match pending.take() {
            // Leading space of a continuation line belongs to the instruction.
            Some((first_commented, mut joined)) => {
                joined.push_str(if commented { uncommented } else { raw });
                (first_commented, joined)
            }
            None => (commented, uncommented.trim_start().to_string()),
        };
        match line.1.trim_end().strip_suffix('\\') {
            Some(continued) => pending = Some((line.0, continued.to_string())),
            None => lines.push(line),
        }
    }
    lines.extend(pending);
    lines
}

/// Where [`env_keys`] is in `NAME=value NAME=value`.
enum At {
    Name,
    ValueStart,
    Bare,
    Quoted(char),
    /// After a backslash, outside quotes or inside the double quotes given.
    Escaped(Option<char>),
}

/// The variables a logical line assigns if it is an `ENV` instruction, and `None` if it
/// is not one. A commented-out `ENV` line counts: it is a suggestion to the person who
/// edits the file. The keyword is case-insensitive and one instruction may assign several
/// variables; the names are returned as written.
fn env_keys(commented: bool, line: &str) -> Option<Vec<String>> {
    let (keyword, rest) = line.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("ENV") {
        return None;
    }
    let rest = rest.trim();
    let first = rest
        .split(|c: char| c == '=' || c.is_whitespace())
        .next()
        .filter(|name| !name.is_empty())?;
    if !rest.strip_prefix(first)?.starts_with('=') {
        // `ENV NAME value`, the form without `=`. In a comment that is prose.
        return (!commented).then(|| vec![first.to_string()]);
    }

    let mut keys = Vec::new();
    let mut name = String::new();
    let mut at = At::Name;
    for c in rest.chars() {
        at = match (at, c) {
            (At::Name, '=') => {
                keys.push(std::mem::take(&mut name));
                At::ValueStart
            }
            (At::Name, c) => {
                if c.is_whitespace() {
                    // A word without `=` assigns nothing.
                    name.clear();
                } else {
                    name.push(c);
                }
                At::Name
            }
            (At::ValueStart | At::Bare, c) if c.is_whitespace() => At::Name,
            (At::ValueStart | At::Bare, '"' | '\'') => At::Quoted(c),
            (At::ValueStart | At::Bare, '\\') => At::Escaped(None),
            (At::Quoted('"'), '\\') => At::Escaped(Some('"')),
            (At::Quoted(quote), c) if c == quote => At::Bare,
            (At::ValueStart | At::Bare | At::Escaped(None), _) => At::Bare,
            (At::Quoted(quote) | At::Escaped(Some(quote)), _) => At::Quoted(quote),
        };
    }
    Some(keys)
}

/// The variables `text` expands with `$NAME` or `${NAME}`.
fn expanded_variables(text: &str) -> Vec<&str> {
    text.split('$')
        .skip(1)
        .filter_map(|after| identifiers(after.trim_start_matches('{')).next())
        .filter(|name| after_dollar_is_name(name))
        .collect()
}

fn after_dollar_is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
}

/// The container files may only suggest variables the exporter reads. The `Containerfile`
/// offered `MARIADB_EXPORTER_TLS_CERT` and `MARIADB_EXPORTER_TLS_KEY`; nothing read them,
/// so setting them left a plaintext listener and no warning.
#[test]
fn container_files_only_name_variables_the_exporter_reads() -> anyhow::Result<()> {
    /// Set by a container file for something other than the exporter.
    const NOT_FOR_THE_EXPORTER: [&str; 1] = ["PATH"];

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    // What the binary reads: the CLI's `env` bindings, and the one variable it reads
    // directly (shown to work in the test above).
    let mut read: Vec<String> = commands::new()
        .get_arguments()
        .filter_map(|arg| arg.get_env())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    read.push(SERVER_LABEL_ENV.to_string());
    assert!(
        read.iter().any(|name| name == "MARIADB_EXPORTER_DSN"),
        "the CLI's env bindings should be found: {read:?}"
    );

    let known = |name: &str| read.iter().any(|known| known == name);

    for file in [
        "Containerfile",
        "Containerfile.mariadb",
        ".github/container/Dockerfile",
    ] {
        let text = std::fs::read_to_string(root.join(file))?;
        for (commented, line) in logical_lines(&text) {
            if let Some(keys) = env_keys(commented, &line) {
                // Every variable an ENV instruction sets or suggests, whatever its name.
                // Its values are literals, except for the variables they expand.
                for name in &keys {
                    assert!(
                        known(name) || NOT_FOR_THE_EXPORTER.contains(&name.as_str()),
                        "{file} sets {name}, which the exporter does not read"
                    );
                }
                for name in expanded_variables(&line) {
                    assert!(
                        known(name) || !name.contains("MARIADB_EXPORTER_"),
                        "{file} expands {name}, which the exporter does not read"
                    );
                }
            } else {
                // Anywhere else, comments included: a name that carries the exporter's
                // prefix, also inside a longer identifier, must be one it reads.
                for name in identifiers(&line).filter(|name| name.contains("MARIADB_EXPORTER_")) {
                    assert!(
                        known(name),
                        "{file} names {name}, which the exporter does not read"
                    );
                }
            }
        }
    }
    Ok(())
}

/// `env_keys` of the one logical line in `text`.
fn keys_of(text: &str) -> Option<Vec<String>> {
    match logical_lines(text).as_slice() {
        [(commented, line)] => env_keys(*commented, line),
        _ => None,
    }
}

#[test]
fn env_instructions_are_read_as_the_dockerfile_parser_reads_them() {
    let keys = |names: &[&str]| Some(names.iter().map(ToString::to_string).collect::<Vec<_>>());

    assert_eq!(
        keys_of("ENV MARIADB_EXPORTER_PORT=\"9306\""),
        keys(&["MARIADB_EXPORTER_PORT"])
    );
    assert_eq!(
        keys_of("# ENV DATA_SOURCE_NAME=\"x\""),
        keys(&["DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("ENV PATH=\"/root/.cargo/bin:${PATH}\""),
        keys(&["PATH"])
    );
    // Several assignments, also when commented out, with quoted values that hold spaces
    // and `=`.
    assert_eq!(
        keys_of("ENV MARIADB_EXPORTER_PORT=9306 DATA_SOURCE_NAME=mysql://x"),
        keys(&["MARIADB_EXPORTER_PORT", "DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("# ENV A=\"one two=3\" B='x y' C=a\\ b D=4"),
        keys(&["A", "B", "C", "D"])
    );
    // Continuation lines, also in the middle of a name.
    assert_eq!(
        keys_of("ENV PATH=/bin \\\n    DATA_SOURCE_NAME=mysql://x"),
        keys(&["PATH", "DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("ENV PATH=/bin MARIADB_EXPO\\\nRTER_TLS_CERT=/c"),
        keys(&["PATH", "MARIADB_EXPORTER_TLS_CERT"])
    );
    assert_eq!(keys_of("# ENV A=1 \\\n#     B=2"), keys(&["A", "B"]));
    // The keyword is case-insensitive; names keep their spelling.
    assert_eq!(
        keys_of("env mariadb_exporter_port=9400"),
        keys(&["mariadb_exporter_port"])
    );
    // The form without `=` is an assignment only in an active instruction.
    assert_eq!(keys_of("ENV LEGACY some value"), keys(&["LEGACY"]));
    assert_eq!(keys_of("# ENV IS case-insensitive"), None);
    assert_eq!(keys_of("# ENV lines below are optional"), None);
    // Not ENV instructions.
    assert_eq!(keys_of("ENVIRONMENT=prod"), None);
    assert_eq!(keys_of("RUN echo ENV X=1"), None);
    assert_eq!(keys_of("ENV"), None);

    assert_eq!(
        expanded_variables("ENV A=\"$MARIADB_EXPORTER_PORT:${MARIADB_EXPORTER_TLS_CERT}\" B=$1"),
        ["MARIADB_EXPORTER_PORT", "MARIADB_EXPORTER_TLS_CERT"]
    );

    let names: Vec<&str> = identifiers("# MARIADB_EXPORTER_PORTx, LEGACY_MARIADB_EXPORTER_PORT.")
        .filter(|token| token.contains("MARIADB_EXPORTER_"))
        .collect();
    assert_eq!(
        names,
        ["MARIADB_EXPORTER_PORTx", "LEGACY_MARIADB_EXPORTER_PORT"]
    );
}

/// The variable must reach the metric, not only the function that reads it. The exporter
/// runs as a child process, so the variable is set in its environment alone.
#[tokio::test]
async fn server_label_variable_sets_the_label_of_the_version_metric() -> anyhow::Result<()> {
    const LABEL: &str = "label-from-the-environment";

    let mut body = String::new();
    // The port is free when it is picked and may be taken before the child binds it.
    for _ in 0..3 {
        let port = common::get_available_port();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mariadb_exporter"));
        command
            .args(["--listen", "127.0.0.1", "--port", &port.to_string()])
            .env("MARIADB_EXPORTER_DSN", common::get_test_dsn())
            .env(SERVER_LABEL_ENV, LABEL)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        // Whatever the test above has set at this moment is not for the child.
        for name in [
            "MARIADB_EXPORTER_SCRAPE_TIMEOUT_MS",
            "MARIADB_EXPORTER_SYSTEM_PROCESS_MEMORY",
            "MARIADB_EXPORTER_EXCLUDE_DATABASES",
        ] {
            command.env_remove(name);
        }
        let mut child = command.spawn()?;
        if common::wait_for_server(port, 100).await {
            body = reqwest::get(format!("{}/metrics", common::get_test_url(port)))
                .await?
                .text()
                .await?;
        }
        child.kill().await?;
        if !body.is_empty() {
            break;
        }
    }

    let expected = format!("mariadb_version_num{{server=\"{LABEL}\"}}");
    assert!(
        body.lines().any(|line| line.starts_with(&expected)),
        "{SERVER_LABEL_ENV} did not reach mariadb_version_num: {body}"
    );
    Ok(())
}
