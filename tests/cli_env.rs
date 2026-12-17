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

/// The logical lines of a Containerfile, each with whether it is commented out.
///
/// A line that ends in a backslash continues on the next one, as the Dockerfile parser
/// joins them before it reads an instruction. Comment lines inside a continued
/// instruction are not part of it: they are returned as lines of their own. Commented
/// lines continue only into commented lines, so that a commented-out example may span
/// several, and a comment that happens to end in a backslash cannot swallow the
/// instruction below it.
fn logical_lines(text: &str) -> Vec<(bool, String)> {
    let mut lines = Vec::new();
    let mut pending: Option<(bool, String)> = None;
    for raw in text.lines() {
        let commented = raw.trim_start().starts_with('#');
        let uncommented = raw.trim_start().trim_start_matches('#');
        let line = match pending.take() {
            Some((false, instruction)) if commented => {
                // A comment inside an active instruction: the instruction goes on.
                lines.push((true, uncommented.trim().to_string()));
                pending = Some((false, instruction));
                continue;
            }
            Some((true, comment)) if !commented => {
                // The comment has ended; this line starts afresh.
                lines.push((true, comment));
                (false, raw.trim_start().to_string())
            }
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

/// Where [`env_instruction`] is in `NAME=value NAME=value`.
#[derive(Clone, Copy)]
enum At {
    Name,
    ValueStart,
    Bare,
    Quoted(char),
    /// After a backslash, outside quotes or inside the double quotes given.
    Escaped(Option<char>),
}

/// What an `ENV` instruction assigns and what its values expand.
#[derive(Debug, Default, PartialEq)]
struct EnvInstruction {
    /// The names it assigns, as written.
    keys: Vec<String>,
    /// The variables its values expand with `$NAME` or `${NAME}`. A dollar sign that is
    /// escaped or inside single quotes is a literal.
    expands: Vec<String>,
}

/// Reads a logical line as an `ENV` instruction; `None` if it is not one. A commented-out
/// `ENV` line counts: it is a suggestion to the person who edits the file. The keyword is
/// case-insensitive and one instruction may assign several variables.
fn env_instruction(commented: bool, line: &str) -> Option<EnvInstruction> {
    let (keyword, rest) = line.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("ENV") {
        return None;
    }
    let rest = rest.trim();
    let first = rest
        .split(|c: char| c == '=' || c.is_whitespace())
        .next()
        .filter(|name| !name.is_empty())?;
    let after_first = rest.strip_prefix(first)?;
    // `ENV NAME value`, the form without `=`: one name, the rest is its value. In a
    // comment that is prose, unless the value is quoted.
    let single_value = !after_first.starts_with('=');
    if single_value && commented && !after_first.trim_start().starts_with(['"', '\'']) {
        return None;
    }

    let mut instruction = EnvInstruction::default();
    let mut name = String::new();
    let mut expanding: Option<String> = None;
    let (mut at, values) = if single_value {
        instruction.keys.push(first.to_string());
        (At::ValueStart, after_first)
    } else {
        (At::Name, rest)
    };
    for c in values.chars() {
        if let Some(variable) = expanding.as_mut() {
            if c.is_ascii_alphanumeric() || c == '_' {
                variable.push(c);
                continue;
            }
            if c == '{' && variable.is_empty() {
                continue;
            }
            instruction
                .expands
                .extend(expanding.take().filter(|variable| !variable.is_empty()));
        }
        if c == '$' && matches!(at, At::ValueStart | At::Bare | At::Quoted('"')) {
            expanding = Some(String::new());
        }
        at = match (at, c) {
            (At::Name, '=') => {
                instruction.keys.push(std::mem::take(&mut name));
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
            (At::ValueStart | At::Bare, c) if c.is_whitespace() && !single_value => At::Name,
            (At::ValueStart | At::Bare, '"' | '\'') => At::Quoted(c),
            (At::ValueStart | At::Bare, '\\') => At::Escaped(None),
            (At::Quoted('"'), '\\') => At::Escaped(Some('"')),
            (At::Quoted(quote), c) if c == quote => At::Bare,
            (At::ValueStart | At::Bare | At::Escaped(None), _) => At::Bare,
            (At::Quoted(quote) | At::Escaped(Some(quote)), _) => At::Quoted(quote),
        };
    }
    instruction
        .expands
        .extend(expanding.filter(|variable| !variable.is_empty()));
    Some(instruction)
}

/// The container files may only suggest variables the exporter reads. The `Containerfile`
/// offered `MARIADB_EXPORTER_TLS_CERT` and `MARIADB_EXPORTER_TLS_KEY`; nothing read them,
/// so setting them left a plaintext listener and no warning.
#[test]
fn container_files_only_name_variables_the_exporter_reads() -> anyhow::Result<()> {
    /// Set by a container file for something other than the exporter.
    const NOT_FOR_THE_EXPORTER: [&str; 1] = ["PATH"];

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    // What the binary reads: the CLI's `env` bindings, the one variable it reads directly
    // (shown to work in the test above), and the log filter's, which `EnvFilter` reads in
    // `src/cli/telemetry.rs`.
    let mut read: Vec<String> = commands::new()
        .get_arguments()
        .filter_map(|arg| arg.get_env())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    read.push(SERVER_LABEL_ENV.to_string());
    read.push(tracing_subscriber::EnvFilter::DEFAULT_ENV.to_string());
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
            if let Some(instruction) = env_instruction(commented, &line) {
                // Every variable an ENV instruction sets or suggests, whatever its name.
                // Its values are literals, except for the variables they expand.
                for name in &instruction.keys {
                    assert!(
                        known(name) || NOT_FOR_THE_EXPORTER.contains(&name.as_str()),
                        "{file} sets {name}, which the exporter does not read"
                    );
                }
                for name in &instruction.expands {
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

/// The names the `ENV` instructions in `text` assign, one list per instruction.
fn keys_of(text: &str) -> Vec<Vec<String>> {
    logical_lines(text)
        .iter()
        .filter_map(|(commented, line)| env_instruction(*commented, line))
        .map(|instruction| instruction.keys)
        .collect()
}

/// The variables the `ENV` instructions in `text` expand.
fn expands_of(text: &str) -> Vec<String> {
    logical_lines(text)
        .iter()
        .filter_map(|(commented, line)| env_instruction(*commented, line))
        .flat_map(|instruction| instruction.expands)
        .collect()
}

#[test]
fn env_instructions_are_read_as_the_dockerfile_parser_reads_them() {
    let one = |names: &[&str]| vec![names.iter().map(ToString::to_string).collect::<Vec<_>>()];
    let none: Vec<Vec<String>> = Vec::new();

    assert_eq!(
        keys_of("ENV MARIADB_EXPORTER_PORT=\"9306\""),
        one(&["MARIADB_EXPORTER_PORT"])
    );
    assert_eq!(
        keys_of("# ENV DATA_SOURCE_NAME=\"x\""),
        one(&["DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("ENV PATH=\"/root/.cargo/bin:${PATH}\""),
        one(&["PATH"])
    );
    // Several assignments, also when commented out, with quoted values that hold spaces
    // and `=`.
    assert_eq!(
        keys_of("ENV MARIADB_EXPORTER_PORT=9306 DATA_SOURCE_NAME=mysql://x"),
        one(&["MARIADB_EXPORTER_PORT", "DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("# ENV A=\"one two=3\" B='x y' C=a\\ b D=4"),
        one(&["A", "B", "C", "D"])
    );
    // Continuation lines, also in the middle of a name.
    assert_eq!(
        keys_of("ENV PATH=/bin \\\n    DATA_SOURCE_NAME=mysql://x"),
        one(&["PATH", "DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("ENV PATH=/bin MARIADB_EXPO\\\nRTER_TLS_CERT=/c"),
        one(&["PATH", "MARIADB_EXPORTER_TLS_CERT"])
    );
    assert_eq!(keys_of("# ENV A=1 \\\n#     B=2"), one(&["A", "B"]));
    // A comment inside a continued instruction is not part of it.
    assert_eq!(
        keys_of("ENV PATH=/bin \\\n    # legacy settings\n    DATA_SOURCE_NAME=mysql://x"),
        one(&["PATH", "DATA_SOURCE_NAME"])
    );
    assert_eq!(
        keys_of("ENV PATH=/bin MARIADB_EXPO\\\n# legacy settings\nRTER_TLS_CERT=/bad"),
        one(&["PATH", "MARIADB_EXPORTER_TLS_CERT"])
    );
    // It is still read as a comment of its own.
    assert_eq!(
        keys_of("ENV PATH=/bin \\\n    # ENV OLD=1\n    NEW=2"),
        vec![
            vec!["OLD".to_string()],
            vec!["PATH".to_string(), "NEW".to_string()]
        ]
    );
    // A comment that ends in a backslash does not swallow the instruction below it.
    assert_eq!(
        keys_of("# see C:\\certs\\\nENV DATA_SOURCE_NAME=mysql://x"),
        one(&["DATA_SOURCE_NAME"])
    );
    // The keyword is case-insensitive; names keep their spelling.
    assert_eq!(
        keys_of("env mariadb_exporter_port=9400"),
        one(&["mariadb_exporter_port"])
    );
    // The form without `=` is one assignment. In a comment it needs a quoted value to
    // be told from prose.
    assert_eq!(keys_of("ENV LEGACY some value"), one(&["LEGACY"]));
    assert_eq!(
        keys_of("# ENV DATA_SOURCE_NAME \"mysql://x\""),
        one(&["DATA_SOURCE_NAME"])
    );
    assert_eq!(keys_of("# ENV IS case-insensitive"), none);
    assert_eq!(keys_of("# ENV lines below are optional"), none);
    // Not ENV instructions.
    assert_eq!(keys_of("ENVIRONMENT=prod"), none);
    assert_eq!(keys_of("RUN echo ENV X=1"), none);
    assert_eq!(keys_of("ENV"), none);

    // Expansions: unquoted, braced and inside double quotes.
    assert_eq!(
        expands_of("ENV A=\"$MARIADB_EXPORTER_PORT:${MARIADB_EXPORTER_TLS_CERT}\" B=$HOME/x"),
        ["MARIADB_EXPORTER_PORT", "MARIADB_EXPORTER_TLS_CERT", "HOME"]
    );
    assert_eq!(expands_of("ENV LEGACY $ONE and ${TWO}"), ["ONE", "TWO"]);
    // Literal dollar signs: escaped, single-quoted, and not followed by a name.
    assert_eq!(
        expands_of("ENV A=\"\\$ESCAPED\" B='$SINGLE' C=\"cost $ NAME\" D=\\$BARE E=$1"),
        ["1"]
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

    // The answer must come from the child: no proxy from the environment in between.
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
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
        let scraped = async {
            if common::wait_for_server(port, 100).await {
                let response = client
                    .get(format!("{}/metrics", common::get_test_url(port)))
                    .send()
                    .await?
                    .error_for_status()?;
                body = response.text().await?;
            }
            anyhow::Ok(())
        }
        .await;
        child.kill().await?;
        scraped?;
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
