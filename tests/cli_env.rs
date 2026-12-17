//! Env-var parsing for the CLI.
//!
//! This is its own test binary — hence its own process — so mutating the environment here
//! cannot race tests in other binaries. Everything that mutates it stays inside a single
//! `#[test]` so the process can still only race itself; the other tests set variables only
//! for a child process, or read none.
use mariadb_exporter::cli::commands;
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

/// `MARIADB_EXPORTER_*` names in `text`, in order of appearance.
fn exporter_variables(text: &str) -> Vec<String> {
    const PREFIX: &str = "MARIADB_EXPORTER_";
    text.match_indices(PREFIX)
        .map(|(start, _)| {
            text.get(start..)
                .unwrap_or_default()
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect()
        })
        .collect()
}

/// Every `.rs` file below `dir`, as text.
fn rust_sources(dir: &std::path::Path, out: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_sources(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(std::fs::read_to_string(&path)?);
        }
    }
    Ok(())
}

/// The container files may only suggest variables the exporter reads. The `Containerfile`
/// offered `MARIADB_EXPORTER_TLS_CERT` and `MARIADB_EXPORTER_TLS_KEY`; nothing read them,
/// so setting them left a plaintext listener and no warning.
#[test]
fn container_files_only_name_variables_the_exporter_reads() -> anyhow::Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    // What the binary reads: the CLI's `env` bindings, plus variables read directly at
    // run time (`env::var("MARIADB_EXPORTER_…")`, not the compile-time `env!`).
    let mut read: Vec<String> = commands::new()
        .get_arguments()
        .filter_map(|arg| arg.get_env())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let mut sources = Vec::new();
    rust_sources(&root.join("src"), &mut sources)?;
    for source in &sources {
        for (start, call) in source.match_indices("env::var(\"") {
            let argument = source.get(start + call.len()..).unwrap_or_default();
            read.extend(
                exporter_variables(argument)
                    .into_iter()
                    .take(1)
                    .filter(|name| argument.starts_with(name.as_str())),
            );
        }
    }
    for expected in ["MARIADB_EXPORTER_DSN", "MARIADB_EXPORTER_SERVER_LABEL"] {
        assert!(
            read.iter().any(|name| name == expected),
            "{expected} should be found among the variables the exporter reads: {read:?}"
        );
    }

    for file in ["Containerfile", ".github/container/Dockerfile"] {
        let text = std::fs::read_to_string(root.join(file))?;
        let named = exporter_variables(&text);
        assert!(!named.is_empty(), "{file} should name at least the port");
        for name in named {
            assert!(
                read.contains(&name),
                "{file} names {name}, which the exporter does not read"
            );
        }
    }
    Ok(())
}
