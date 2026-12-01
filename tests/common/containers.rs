#![allow(dead_code)]

use nix::unistd::geteuid;
use std::{env, path::Path};

fn socket_exists(host: &str) -> bool {
    if let Some(path) = host.strip_prefix("unix://") {
        Path::new(path).exists()
    } else {
        true
    }
}

fn testcontainers_runtime_candidates() -> Vec<String> {
    let mut candidates = vec!["unix:///var/run/docker.sock".to_string()];
    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        candidates.push(format!("unix://{runtime_dir}/.docker/run/docker.sock"));
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        candidates.push(format!("unix://{home}/.docker/run/docker.sock"));
        candidates.push(format!("unix://{home}/.docker/desktop/docker.sock"));
    }
    candidates
}

fn find_container_runtime() -> Option<String> {
    // Honor explicit DOCKER_HOST if present and reachable.
    if let Ok(existing) = env::var("DOCKER_HOST")
        && !existing.is_empty()
        && socket_exists(&existing)
    {
        return Some(existing);
    }

    testcontainers_runtime_candidates()
        .into_iter()
        .find(|candidate| socket_exists(candidate))
}

fn detect_podman_socket() -> Option<String> {
    let uid = geteuid().as_raw();
    let candidates = [
        format!("unix:///run/user/{uid}/podman/podman.sock"),
        "unix:///run/podman/podman.sock".to_string(),
        "unix:///var/run/podman/podman.sock".to_string(),
    ];

    candidates
        .into_iter()
        .find(|candidate| socket_exists(candidate))
}

fn should_require_container_runtime() -> bool {
    let in_ci = env::var("CI").is_ok_and(|value| value.eq_ignore_ascii_case("true"));
    let force = env::var("MARIADB_EXPORTER_REQUIRE_TESTCONTAINERS")
        .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE"));

    in_ci || force
}

pub fn ensure_container_runtime_for_test(test_name: &str) -> anyhow::Result<bool> {
    if find_container_runtime().is_some() {
        return Ok(true);
    }

    let mut message = format!(
        "No container runtime socket found (checked Podman + Docker), cannot run {test_name}"
    );

    if let Some(podman_socket) = detect_podman_socket() {
        message.push_str(". Podman socket detected at ");
        message.push_str(&podman_socket);
        message.push_str("; set DOCKER_HOST to this value so testcontainers can use it");
    }

    if should_require_container_runtime() {
        anyhow::bail!("{message}");
    }

    eprintln!("{message}; skipping");
    Ok(false)
}

/// Settles a container that failed to start: an error when the container runtime is
/// required (`CI=true` or `MARIADB_EXPORTER_REQUIRE_TESTCONTAINERS=1`), otherwise a logged
/// skip. A strict run must never pass a test that did not run.
///
/// # Errors
///
/// Returns the start failure when the runtime is required.
pub fn container_start_failed(
    test_name: &str,
    error: &dyn std::fmt::Display,
) -> anyhow::Result<()> {
    if should_require_container_runtime() {
        anyhow::bail!("{test_name}: the container failed to start: {error}");
    }
    eprintln!("Skipping {test_name}: the container failed to start: {error}");
    Ok(())
}

/// Starts a disposable `MariaDB` container with extra server options and returns it with a
/// pool bound to it, for tests that need server settings or statistics of their own.
///
/// `server_args` are passed to `mariadbd` (for example `--performance-schema=ON`). Returns
/// `Ok(None)` for a logged skip when no container runtime is usable and the runtime is not
/// required; a required runtime that fails is an error.
///
/// # Errors
///
/// Returns an error when the runtime is required but missing or the container fails to
/// start, or when connecting to the started container fails.
pub async fn isolated_mariadb(
    test_name: &str,
    server_args: &[&str],
) -> anyhow::Result<
    Option<(
        testcontainers_modules::testcontainers::ContainerAsync<
            testcontainers_modules::mariadb::Mariadb,
        >,
        sqlx::MySqlPool,
    )>,
> {
    use testcontainers_modules::{
        mariadb::Mariadb,
        testcontainers::{ImageExt, core::IntoContainerPort, runners::AsyncRunner},
    };

    if !ensure_container_runtime_for_test(test_name)? {
        return Ok(None);
    }

    let mut cmd = vec!["mariadbd".to_string()];
    cmd.extend(server_args.iter().map(ToString::to_string));

    let mut last_error = None;
    let mut container = None;
    for attempt in 1..=3_u64 {
        match Mariadb::default()
            .with_tag("11.8")
            .with_env_var("MARIADB_ROOT_PASSWORD", "root")
            .with_env_var("MARIADB_ROOT_HOST", "%")
            .with_cmd(cmd.clone())
            .start()
            .await
        {
            Ok(started) => {
                container = Some(started);
                break;
            }
            Err(e) => {
                eprintln!("starting MariaDB for {test_name} failed (attempt {attempt}/3): {e}");
                last_error = Some(e);
                tokio::time::sleep(std::time::Duration::from_secs(attempt * 5)).await;
            }
        }
    }
    let Some(container) = container else {
        let error = last_error.map_or_else(|| "no attempt was made".to_string(), |e| e.to_string());
        container_start_failed(test_name, &error)?;
        return Ok(None);
    };

    let port = container.get_host_port_ipv4(3306.tcp()).await?;
    let host = container.get_host().await?.to_string();
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(std::time::Duration::from_secs(30))
        .connect(&format!("mysql://root:root@{host}:{port}/mysql"))
        .await?;
    Ok(Some((container, pool)))
}
