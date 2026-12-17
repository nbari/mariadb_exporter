#![allow(dead_code)]

use anyhow::{Context, Result, ensure};
use sqlx::{MySqlPool, mysql::MySqlPoolOptions};
use std::{
    env,
    path::Path,
    process::{Command, Output},
    time::{Duration, Instant},
};
use ulid::Ulid;

fn required() -> bool {
    env::var("CI").is_ok_and(|v| v.eq_ignore_ascii_case("true"))
        || env::var("MARIADB_EXPORTER_REQUIRE_TESTCONTAINERS")
            .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE"))
}

pub fn container_start_failed(test: &str, error: &dyn std::fmt::Display) -> Result<()> {
    if required() {
        anyhow::bail!("{test}: {error}");
    }
    eprintln!("Skipping {test}: {error}");
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Runtime(&'static str);

impl Runtime {
    fn command(self) -> Command {
        let mut command = Command::new(self.0);
        // Podman's Docker-compatible client also accepts CONTAINER_HOST.
        if let Some(host) = env::var_os("DOCKER_HOST") {
            command.env("CONTAINER_HOST", host);
        }
        command
    }

    pub fn for_test(test: &str) -> Result<Option<Self>> {
        let mut errors = Vec::new();
        for cli in ["docker", "podman"] {
            let runtime = Self(cli);
            match runtime.output(&["info"]) {
                Ok(_) => return Ok(Some(runtime)),
                Err(error) => errors.push(error.to_string()),
            }
        }
        container_start_failed(test, &errors.join("; "))?;
        Ok(None)
    }

    fn output(self, args: &[&str]) -> Result<Output> {
        checked_output(self.command().args(args))
    }

    fn host(self) -> Result<String> {
        if let Ok(endpoint) = env::var("DOCKER_HOST").or_else(|_| env::var("CONTAINER_HOST"))
            && let Some(host) = url::Url::parse(&endpoint)?.host_str()
        {
            return Ok(host.to_owned());
        }
        if Path::new("/.dockerenv").exists()
            && let Ok(output) = self.output(&[
                "network",
                "inspect",
                "bridge",
                "--format",
                "{{range .IPAM.Config}}{{.Gateway}}{{end}}",
            ])
            && let Ok(gateway) = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<std::net::Ipv4Addr>()
        {
            return Ok(gateway.to_string());
        }
        Ok("127.0.0.1".into())
    }

    pub fn network(self) -> Result<Resource> {
        let name = format!(
            "mariadb-repl-{}",
            Ulid::generate().to_string().to_ascii_lowercase()
        );
        self.output(&["network", "create", &name])?;
        Ok(Resource {
            runtime: self,
            name,
            kind: ResourceKind::Network,
        })
    }

    pub async fn start(self, tag: &str, run_args: &[&str], command: &[&str]) -> Result<MariaDb> {
        let host = self.host()?;
        let publish = if host == "127.0.0.1" {
            "127.0.0.1::3306"
        } else {
            "3306"
        };
        let mut create = self.command();
        create
            .args([
                "create",
                "--publish",
                publish,
                "--env",
                "MARIADB_ROOT_PASSWORD=root",
                "--env",
                "MARIADB_ROOT_HOST=%",
                "--env",
                "MARIADB_DATABASE=test",
            ])
            .args(run_args)
            .arg(format!("docker.io/library/mariadb:{tag}"))
            .args(command);
        tokio::task::spawn_blocking(move || {
            let output = checked_output(&mut create)?;
            let resource = Resource {
                runtime: self,
                name: String::from_utf8(output.stdout)?.trim().to_owned(),
                kind: ResourceKind::Container,
            };
            self.output(&["start", &resource.name])?;
            let port = self.output(&["port", &resource.name, "3306/tcp"])?;
            let port = String::from_utf8(port.stdout)?;
            let port = port
                .lines()
                .filter_map(|s| s.parse::<std::net::SocketAddr>().ok())
                .find(std::net::SocketAddr::is_ipv4)
                .context("missing published IPv4 port for MariaDB")?
                .port();
            let container = MariaDb {
                resource,
                host,
                port,
            };
            // The entrypoint starts a temporary socket-only server during initialization.
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                let logs = container.logs()?;
                if logs.contains("port: 3306") {
                    return Ok(container);
                }
                let state = self.output(&[
                    "inspect",
                    "--format",
                    "{{.State.Running}}",
                    &container.resource.name,
                ])?;
                ensure!(
                    state.stdout.trim_ascii() == b"true" && Instant::now() < deadline,
                    "MariaDB failed to become ready:\n{logs}"
                );
                std::thread::sleep(Duration::from_millis(300));
            }
        })
        .await?
    }
}

fn checked_output(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("could not run {:?}", command.get_program()))?;
    ensure!(
        output.status.success(),
        "{:?} {:?}: {}",
        command.get_program(),
        command.get_args().next().unwrap_or_default(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

enum ResourceKind {
    Container,
    Network,
}

pub struct Resource {
    runtime: Runtime,
    pub name: String,
    kind: ResourceKind,
}

impl Drop for Resource {
    fn drop(&mut self) {
        // Complete cleanup before the test runtime exits and before dropping its network.
        let args: &[&str] = match self.kind {
            ResourceKind::Container => &["rm", "--force", "--volumes", &self.name],
            ResourceKind::Network => &["network", "rm", &self.name],
        };
        if let Err(error) = self.runtime.output(args) {
            eprintln!("Cleaning up {}: {error}", self.name);
        }
    }
}

pub struct MariaDb {
    resource: Resource,
    pub host: String,
    pub port: u16,
}

impl MariaDb {
    pub fn logs(&self) -> Result<String> {
        let out = self
            .resource
            .runtime
            .output(&["logs", &self.resource.name])?;
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }

    /// Runs a shell script inside the container and returns what it printed.
    pub fn exec(&self, script: &str) -> Result<String> {
        let out =
            self.resource
                .runtime
                .output(&["exec", &self.resource.name, "sh", "-ec", script])?;
        Ok(String::from_utf8(out.stdout)?)
    }

    pub fn dsn(&self, db: &str) -> String {
        format!("mysql://root:root@{}:{}/{db}", self.host, self.port)
    }

    pub async fn pool(&self, db: &str) -> Result<MySqlPool> {
        Ok(MySqlPoolOptions::new()
            .max_connections(3)
            .acquire_timeout(Duration::from_secs(30))
            .connect(&self.dsn(db))
            .await?)
    }
}

/// Starts a dedicated `MariaDB` 11.8 instance with the given server options.
pub async fn isolated_mariadb(
    test: &str,
    server_args: &[&str],
) -> Result<Option<(MariaDb, MySqlPool)>> {
    let Some(runtime) = Runtime::for_test(test)? else {
        return Ok(None);
    };
    let mut command = vec!["mariadbd"];
    command.extend_from_slice(server_args);
    for attempt in 1..=3 {
        match runtime.start("11.8", &[], &command).await {
            Ok(container) => {
                let pool = container.pool("mysql").await?;
                return Ok(Some((container, pool)));
            }
            Err(error) if attempt < 3 => {
                eprintln!(
                    "starting MariaDB for {test} failed (attempt {attempt}/3): {error}; retrying"
                );
                tokio::time::sleep(Duration::from_secs(attempt * 5)).await;
            }
            Err(error) => container_start_failed(test, &error)?,
        }
    }
    Ok(None)
}
