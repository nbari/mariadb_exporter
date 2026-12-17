//! Env-var parsing for the CLI.
//!
//! This is its own test binary — hence its own process — so mutating the environment here
//! cannot race tests in other binaries. Everything that mutates it stays inside a single
//! `#[test]` so the process can still only race itself. The other tests set variables only
//! for a child process, or build the CLI, which reads the environment (clap looks every
//! `env` binding up when the argument is defined) through `std::env`, as `temp_env` writes
//! it, and assert on names only, never on a value another test may be changing.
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

/// The variable a Containerfile line assigns with `ENV`, also when the line is commented
/// out: such a line is a suggestion to the person who edits the file.
fn env_assignment(line: &str) -> Option<&str> {
    let instruction = line.trim_start().trim_start_matches('#').trim_start();
    let rest = instruction.strip_prefix("ENV")?;
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let name = identifiers(rest.split(['=', ' ', '\t']).find(|part| !part.is_empty())?).next()?;
    // Prose such as "ENV lines below" is not an assignment.
    name.chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        .then_some(name)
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

    for file in [
        "Containerfile",
        "Containerfile.mariadb",
        ".github/container/Dockerfile",
    ] {
        let text = std::fs::read_to_string(root.join(file))?;

        // Anywhere in the file, comments included: a name that carries the exporter's
        // prefix, also inside a longer identifier, must be one it reads.
        for name in identifiers(&text).filter(|token| token.contains("MARIADB_EXPORTER_")) {
            assert!(
                read.iter().any(|known| known == name),
                "{file} names {name}, which the exporter does not read"
            );
        }

        // Every variable an ENV line sets or suggests, whatever its name.
        for name in text.lines().filter_map(env_assignment) {
            assert!(
                read.iter().any(|known| known == name) || NOT_FOR_THE_EXPORTER.contains(&name),
                "{file} sets {name}, which the exporter does not read"
            );
        }
    }
    Ok(())
}

#[test]
fn env_assignments_are_recognized_in_active_and_commented_lines() {
    assert_eq!(
        env_assignment("ENV MARIADB_EXPORTER_PORT=\"9306\""),
        Some("MARIADB_EXPORTER_PORT")
    );
    assert_eq!(
        env_assignment("# ENV DATA_SOURCE_NAME=\"x\""),
        Some("DATA_SOURCE_NAME")
    );
    assert_eq!(env_assignment("  #ENV LEGACY value"), Some("LEGACY"));
    assert_eq!(
        env_assignment("ENV PATH=\"/root/.cargo/bin:${PATH}\""),
        Some("PATH")
    );
    assert_eq!(env_assignment("# ENV lines below are optional"), None);
    assert_eq!(env_assignment("ENVIRONMENT=prod"), None);
    assert_eq!(env_assignment("RUN echo ENV X=1"), None);

    let names: Vec<&str> = identifiers("# MARIADB_EXPORTER_PORTx, LEGACY_MARIADB_EXPORTER_PORT.")
        .filter(|token| token.contains("MARIADB_EXPORTER_"))
        .collect();
    assert_eq!(
        names,
        ["MARIADB_EXPORTER_PORTx", "LEGACY_MARIADB_EXPORTER_PORT"]
    );
}
