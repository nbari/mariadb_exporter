# Get the current user ID and group ID
uid := `id -u`
gid := `id -g`

default: test
  @just --list

import '.justfiles/release.just'

# `just bump` stamps the release version into the Grafana dashboard as well;
# `dashboard_is_tagged_with_the_crate_version` checks it.
export RELEASE_BUMP_FILES := "grafana/dashboard.json"

_release-bump-metadata version:
    #!/usr/bin/env bash
    set -euo pipefail
    jq --arg ver {{quote(version)}} '
      .tags = ((.tags // []) | map(select(test("^[0-9]+\\.[0-9]+\\.[0-9]+") | not))) + [$ver] |
      .version = .version + 1
    ' grafana/dashboard.json > grafana/dashboard.json.tmp
    mv grafana/dashboard.json.tmp grafana/dashboard.json

# Test suite
test: clippy fmt
  @echo "🧪 Checking MariaDB..."
  @if mariadb-admin ping -h "${MARIADB_HOST:-127.0.0.1}" -P "${MARIADB_PORT:-3306}" -u"${MARIADB_USER:-root}" -p"${MARIADB_PASS:-root}" --silent >/dev/null 2>&1; then \
    echo "✅ MariaDB already reachable on ${MARIADB_HOST:-127.0.0.1}:${MARIADB_PORT:-3306} (using existing instance)"; \
  elif command -v podman >/dev/null 2>&1; then \
    echo "🚀 MariaDB not reachable, starting it with podman..."; \
    just mariadb; \
    echo "⏳ Waiting for MariaDB to be ready..."; \
    sleep 3; \
    timeout 30 bash -c 'until podman exec mariadb_exporter_db mariadb-admin ping -h "127.0.0.1" -proot --silent; do sleep 1; done' || (echo "❌ MariaDB failed to start" && exit 1); \
    echo "✅ MariaDB is ready"; \
  else \
    echo "❌ MariaDB not reachable on ${MARIADB_HOST:-127.0.0.1}:${MARIADB_PORT:-3306} and podman not found."; \
    echo "   Start MariaDB yourself (e.g. run 'just mariadb' on the host)."; \
    exit 1; \
  fi
  @echo "🧪 Running setup check..."
  @if [ -f scripts/setup-local-test-db.sh ]; then \
    scripts/setup-local-test-db.sh || (echo "❌ Test database setup failed. Fix the issues above before running tests." && exit 1); \
  fi
  @echo "🔧 Using local test database (honoring a pre-set MARIADB_EXPORTER_DSN)..."
  MARIADB_EXPORTER_DSN="${MARIADB_EXPORTER_DSN:-mysql://root:root@127.0.0.1:3306/mysql}" cargo test --locked -- --nocapture
  MARIADB_EXPORTER_DSN="${MARIADB_EXPORTER_DSN:-mysql://root:root@127.0.0.1:3306/mysql}" cargo test --locked --features telemetry -- --nocapture

# Linting
clippy:
  cargo clippy --locked --all-targets
  cargo clippy --locked --all-targets --all-features

# CI installs the latest stable through rustup, so it always uses the newest stable
# clippy. Each release adds lints, and this repo denies `clippy::pedantic`, so a
# stale local toolchain passes `just clippy` while CI fails. The devcontainer is
# especially prone to this: Rust comes from the base image and `.rustup` lives in a
# named volume that survives rebuilds, so it never updates on its own.

# Update the Rust toolchain to the latest stable (what CI lints with)
update-rust:
  #!/usr/bin/env bash
  set -euo pipefail
  rustup update stable
  rustup default stable
  rustup component add rustfmt clippy rust-analyzer
  echo "✅ $(rustc --version) / $(cargo clippy --version)"

# Verify the local toolchain matches the latest stable that CI will lint with
check-toolchain:
  #!/usr/bin/env bash
  set -euo pipefail
  if rustup check | grep -q "update available"; then
    echo "⚠️  Local Rust is behind the latest stable — CI lints with the newer one:"
    rustup check | grep "update available" || true
    echo "   Run: just update-rust"
    exit 1
  fi
  echo "✅ toolchain is current: $(rustc --version)"

# Formatting check
fmt:
  cargo fmt --all -- --check

# Coverage report
coverage:
  CARGO_INCREMENTAL=0 RUSTFLAGS='-Cinstrument-coverage' LLVM_PROFILE_FILE='coverage-%p-%m.profraw' cargo test --all-features
  grcov . --binary-path ./target/debug/deps/ -s . -t html --branch --ignore-not-existing --ignore '../*' --ignore "/*" -o target/coverage/html
  firefox target/coverage/html/index.html
  rm -rf *.profraw

# Update dependencies
update:
  cargo update

# Clean build artifacts
clean:
  cargo clean

# Get current version
version:
    @cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].version'

# Release the tested develop commit and fast-forward main (see RELEASING.md)
release:
    @bash .github/scripts/release-develop.sh

# Build and smoke-test the release image for this Linux host
image:
    #!/usr/bin/env bash
    set -euo pipefail
    case "$(uname -s):$(uname -m)" in
        Linux:x86_64) arch=amd64; target=x86_64-unknown-linux-musl ;;
        Linux:aarch64) arch=arm64; target=aarch64-unknown-linux-musl ;;
        *) echo "Use a Linux amd64 or arm64 host to build the native image." >&2; exit 1 ;;
    esac
    export CONTAINER_ENGINE="${CONTAINER_ENGINE:-podman}"
    cargo build --release --locked --no-default-features --target "$target"
    metadata="$(cargo metadata --no-deps --format-version 1 --locked)"
    target_dir="$(jq -er '.target_directory' <<<"$metadata")"
    version="$(jq -er '.packages[0].version' <<<"$metadata")"
    bash .github/container/build-native.sh "$arch" "$target_dir/$target/release/mariadb_exporter" mariadb_exporter:local
    bash .github/container/smoke-test.sh mariadb_exporter:local "$version"

# Watch for changes and run. `just watch telemetry` rebuilds with OTLP enabled.
watch features="":
  cargo watch -x "run --features '{{features}}' -- --collector.default --collector.exporter --collector.tls --collector.query_response_time --collector.statements --collector.schema --collector.auto_increment --collector.activity --collector.index_usage --collector.replication --collector.locks --collector.metadata --collector.userstat --collector.innodb --collector.system -v"

# Bring up the on-demand devcontainer observability stack (Prometheus + Grafana).
# Defined behind the "observability" profile in .devcontainer/compose.yaml so a plain
# `devpod up` (app + mariadb only) stays lean. Prometheus scrapes app:9306 by service
# name and Grafana hot-reloads grafana/dashboard.json. Run the exporter in the app
# container first (`just watch`). Grafana http://localhost:3001, Prometheus :9091
# (host ports offset from 3000/9090 so this coexists with another exporter's stack).
metrics-dev:
  @./scripts/metrics-dev up

# Backward-compatible singular spelling
metric-dev: metrics-dev

# Stop the on-demand devcontainer observability stack (Prometheus + Grafana)
metrics-dev-stop:
  @./scripts/metrics-dev down

# Backward-compatible singular spelling
metric-dev-stop: metrics-dev-stop

# get metrics curl
curl:
  curl -s 0:9306/metrics

mariadb version="11.4":
  mkdir -p db/data db/conf
  podman run --rm -d --name mariadb_exporter_db \
    -e MARIADB_ROOT_PASSWORD=root \
    -e MARIADB_ROOT_HOST=% \
    -e MARIADB_DATABASE=mysql \
    -p 3306:3306 \
    -v ${PWD}/db/conf:/etc/mysql/conf.d:Z \
    -v ${PWD}/db/data:/var/lib/mysql:Z \
    --health-cmd="mariadb-admin ping -h 127.0.0.1 -proot --silent" \
    --health-interval=10s \
    --health-timeout=5s \
    --health-retries=5 \
    --userns keep-id:uid={{ uid }},gid={{ gid }} \
    --user {{ uid }}:{{ gid }} \
    mariadb:{{ version }}

jaeger:
  podman run --rm -d --name jaeger \
    -e COLLECTOR_OTLP_ENABLED=true \
    -p 16686:16686 \
    -p 4317:4317 \
    -p 4318:4318 \
    jaegertracing/all-in-one:latest

stop-containers:
  @for c in metrics-stack mariadb_exporter_db jaeger; do \
        podman stop $c 2>/dev/null || true; \
  done

# Test against supported MariaDB LTS versions
test-all-mariadb:
    #!/usr/bin/env bash
    set -euo pipefail

    VERSIONS=(10.11 11.4 11.8 12.3)
    FAILED=()

    echo "🚀 Starting all MariaDB versions..."
    idx=0
    for v in "${VERSIONS[@]}"; do
        PORT=$((3310 + idx))
        NAME="mariadb${v//./}"
        podman run -d --name "${NAME}" \
            -e MARIADB_ROOT_PASSWORD=root \
            -e MARIADB_ROOT_HOST=% \
            -e MARIADB_DATABASE=mysql \
            -v ${PWD}/db/conf:/etc/mysql/conf.d:Z \
            -p ${PORT}:3306 \
            mariadb:${v} >/dev/null 2>&1 || true
        idx=$((idx + 1))
    done

    echo "⏳ Waiting for MariaDB instances to be ready..."
    sleep 5

    for v in "${VERSIONS[@]}"; do
        NAME="mariadb${v//./}"
        timeout 30 bash -c "until podman exec ${NAME} mariadb-admin ping -h 127.0.0.1 -proot --silent >/dev/null 2>&1; do sleep 1; done" || true
    done

    echo ""
    idx=0
    for v in "${VERSIONS[@]}"; do
        PORT=$((3310 + idx))
        NAME="mariadb${v//./}"
        echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
        echo "🐬 Testing MariaDB ${v} (port ${PORT})"
        echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"

        if MARIADB_EXPORTER_DSN="mysql://root:root@127.0.0.1:${PORT}/mysql" \
           cargo test --quiet 2>&1 | tail -5; then
            echo "✅ MariaDB ${v} passed"
        else
            echo "❌ MariaDB ${v} failed"
            FAILED+=("${v}")
        fi
        idx=$((idx + 1))
        echo ""
    done

    echo "🧹 Cleaning up containers..."
    for v in "${VERSIONS[@]}"; do
        NAME="mariadb${v//./}"
        podman stop "${NAME}" >/dev/null 2>&1 || true
        podman rm "${NAME}" >/dev/null 2>&1 || true
    done

    if [ ${#FAILED[@]} -eq 0 ]; then
        echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
        echo "✅ All MariaDB versions passed!"
        echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    else
        echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
        echo "❌ Failed versions: ${FAILED[*]}"
        echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
        exit 1
    fi

# Test against specific MariaDB version
test-mariadb version:
    #!/usr/bin/env bash
    VERSION="{{version}}"
    PORT_SUFFIX="${VERSION//./}"
    PORT="33${PORT_SUFFIX: -2}"
    echo "🐬 Starting MariaDB ${VERSION} on port ${PORT}..."
    podman run -d --name mariadb${PORT_SUFFIX} \
        -e MARIADB_ROOT_PASSWORD=root \
        -e MARIADB_ROOT_HOST=% \
        -e MARIADB_DATABASE=mysql \
        -p ${PORT}:3306 \
        -v ${PWD}/db:/etc/mysql/conf.d:Z \
        -v ${PWD}/db/data:/var/lib/mysql:Z \
        mariadb:${VERSION}

    echo "⏳ Waiting for MariaDB to be ready..."
    sleep 3
    timeout 30 bash -c "until podman exec mariadb${PORT_SUFFIX} mariadb-admin ping -h 127.0.0.1 -proot --silent >/dev/null 2>&1; do sleep 1; done"

    echo "🧪 Running tests..."
    MARIADB_EXPORTER_DSN="mysql://root:root@127.0.0.1:${PORT}/mysql" cargo test

    echo "🧹 Cleaning up..."
    podman stop mariadb${PORT_SUFFIX} && podman rm mariadb${PORT_SUFFIX}

# Validate Grafana dashboard
validate-dashboard:
  @./scripts/validate-dashboard.sh

# Run local Prometheus + Grafana stack against exporter (podman)
metrics target="host.containers.internal:9306" image="mariadb-exporter-stack" name="metrics-stack" prom_volume="prom_data":
  # Build the stack image if it's missing so `just metrics` works without a manual build step
  if ! podman image exists "{{image}}"; then \
    podman build -t "{{image}}" grafana; \
  fi
  # Replace any existing container with the same name to avoid conflicts
  podman rm -f {{name}} 2>/dev/null || true
  # Ensure a persistent volume for Prometheus data
  if ! podman volume exists "{{prom_volume}}"; then \
    podman volume create "{{prom_volume}}"; \
  fi
  podman run -d \
    --name {{name}} \
    --add-host=host.containers.internal:host-gateway \
    -e EXPORTER_TARGET={{target}} \
    -e GF_AUTH_ANONYMOUS_ENABLED=true \
    -e GF_AUTH_ANONYMOUS_ORG_ROLE=Admin \
    -e GF_SECURITY_DISABLE_LOGIN_FORM=true \
    -p 3000:3000 -p 9090:9090 \
    -v {{prom_volume}}:/var/lib/prometheus \
    {{image}}

restart-metrics target="host.containers.internal:9306" image="mariadb-exporter-stack" name="metrics-stack" prom_volume="prom_data":
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🛑 Stopping existing metrics-stack container..."
  podman rm -f {{name}} 2>/dev/null || true

  echo "🔍 Checking if dashboard.json changed..."
  REBUILD=0

  # Check if image exists
  if ! podman image exists "{{image}}"; then
    echo "📦 Image doesn't exist, will build..."
    REBUILD=1
  else
    # Get image creation time
    IMAGE_TIME=$(podman inspect {{image}} --format='{{{{.Created}}}}' 2>/dev/null || echo "")

    if [ -n "$IMAGE_TIME" ]; then
      # Convert image time to epoch (works with ISO 8601 format)
      IMAGE_EPOCH=$(date -d "$IMAGE_TIME" +%s 2>/dev/null || echo "0")

      # Get dashboard.json modification time
      DASHBOARD_EPOCH=$(stat -c %Y grafana/dashboard.json 2>/dev/null || echo "0")

      if [ "$DASHBOARD_EPOCH" -gt "$IMAGE_EPOCH" ]; then
        echo "📊 Dashboard changed ($(date -d @$DASHBOARD_EPOCH '+%Y-%m-%d %H:%M:%S') > $(date -d @$IMAGE_EPOCH '+%Y-%m-%d %H:%M:%S')), rebuilding image..."
        REBUILD=1
      else
        echo "✅ Dashboard unchanged, reusing existing image"
      fi
    else
      echo "⚠️  Could not get image time, rebuilding to be safe..."
      REBUILD=1
    fi
  fi

  if [ "$REBUILD" -eq 1 ]; then
    echo "🔨 Building Grafana stack image..."
    podman build -t "{{image}}" grafana
  fi

  if ! podman volume exists "{{prom_volume}}"; then
    echo "📦 Creating Prometheus volume..."
    podman volume create "{{prom_volume}}"
  fi

  echo "🚀 Starting metrics-stack container..."
  podman run -d \
    --name {{name}} \
    --add-host=host.containers.internal:host-gateway \
    -e EXPORTER_TARGET={{target}} \
    -e GF_AUTH_ANONYMOUS_ENABLED=true \
    -e GF_AUTH_ANONYMOUS_ORG_ROLE=Admin \
    -e GF_SECURITY_DISABLE_LOGIN_FORM=true \
    -p 3000:3000 -p 9090:9090 \
    -v {{prom_volume}}:/var/lib/prometheus \
    {{image}}

  echo "✅ Metrics stack restarted!"
  echo "🌐 Grafana: http://localhost:3000"
  echo "📊 Prometheus: http://localhost:9090"

# Run all validations (tests + dashboard)
validate-all: test validate-dashboard
  @echo "✅ All validations passed!"

# Build container image (standalone exporter)
build-image:
  podman build -t mariadb_exporter:latest -f Containerfile .

# Test multi-arch container build (like GitHub Actions, without pushing)
test-container-build:
  #!/usr/bin/env bash
  set -euo pipefail

  VERSION=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].version')
  echo "🐳 Testing container build for version ${VERSION}"

  # Build for native platform only (for local testing without QEMU)
  # CI/CD will build multi-arch with --platform linux/amd64,linux/arm64
  podman build \
    -t mariadb_exporter:test-${VERSION} \
    -f Containerfile \
    .

  echo "✅ Container build successful!"
  echo "Test with: podman run --rm mariadb_exporter:test-${VERSION} --version"
  echo "📦 Manifest: mariadb_exporter:test-${VERSION}"
  echo ""
  echo "🔍 To inspect:"
  echo "   podman manifest inspect mariadb_exporter:test-${VERSION}"
  echo ""
  echo "🧹 To clean up:"
  echo "   podman manifest rm mariadb_exporter:test-${VERSION}"

# Build combined MariaDB + exporter image (realistic socket testing)
build-image-combined:
  podman build -t mariadb_exporter:combined -f Containerfile.mariadb .

# Test socket connection (combined container - most realistic)
test-socket:
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🔧 Building combined MariaDB + exporter image..."
  just build-image-combined

  echo ""
  echo "🚀 Starting combined container..."
  podman run --rm -d --name mariadb_socket_test \
    -e MARIADB_ROOT_PASSWORD=root \
    -e MARIADB_DATABASE=mysql \
    -p 3307:3306 \
    -p 9308:9306 \
    mariadb_exporter:combined

  echo "⏳ Waiting for services to be ready..."
  sleep 10

  # Wait for MariaDB
  timeout 30 bash -c '
    until podman exec mariadb_socket_test mariadb-admin ping -h localhost -uroot -proot --silent 2>/dev/null; do
      sleep 1
    done
  ' || {
    echo "❌ MariaDB failed to start"
    podman logs mariadb_socket_test
    podman stop mariadb_socket_test || true
    exit 1
  }

  # Wait for exporter
  timeout 30 bash -c '
    until podman exec mariadb_socket_test wget -qO- http://localhost:9306/health 2>/dev/null | grep -q "ok"; do
      sleep 1
    done
  ' || {
    echo "❌ Exporter failed to start"
    podman logs mariadb_socket_test | tail -50
    podman stop mariadb_socket_test || true
    exit 1
  }

  echo "✅ Both services are ready!"
  echo ""

  # Test metrics
  echo "🧪 Testing metrics via socket connection..."
  if podman exec mariadb_socket_test wget -qO- http://localhost:9306/metrics | grep -q "mariadb_up 1"; then
    echo "✅ Socket connection successful!"
    echo ""
    echo "📊 Sample metrics:"
    podman exec mariadb_socket_test wget -qO- http://localhost:9306/metrics | grep -E "^mariadb_(up|version|exporter)" | head -8
  else
    echo "❌ Socket connection failed!"
    podman logs mariadb_socket_test | tail -50
    podman stop mariadb_socket_test || true
    exit 1
  fi

  echo ""
  echo "🧹 Cleaning up..."
  podman stop mariadb_socket_test || true
  echo "✅ Test complete!"
