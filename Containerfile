# Build stage
FROM rust:1-alpine AS builder

ARG TARGETPLATFORM
# Published images use the minimal default; developers may opt in when building.
ARG CARGO_FEATURES=""

# Install build dependencies (rustls only, no OpenSSL needed)
RUN apk add --no-cache musl-dev

WORKDIR /build

# Determine the Rust target based on platform early
RUN RUST_TARGET=""; \
    case "$TARGETPLATFORM" in \
        linux/amd64) RUST_TARGET=x86_64-unknown-linux-musl ;; \
        linux/arm64) RUST_TARGET=aarch64-unknown-linux-musl ;; \
        *) echo "Unsupported platform: $TARGETPLATFORM" && exit 1 ;; \
    esac && \
    echo "RUST_TARGET=$RUST_TARGET" > /tmp/rust_target.env && \
    echo "Building for target: $RUST_TARGET" && \
    if [ "$RUST_TARGET" != "x86_64-unknown-linux-musl" ]; then \
        rustup target add "$RUST_TARGET"; \
    fi

# Copy manifests only (for dependency caching)
COPY Cargo.toml Cargo.lock build.rs ./

# Create dummy main.rs to build dependencies only
RUN mkdir -p src/bin && \
    echo 'fn main() {}' > src/bin/mariadb_exporter.rs && \
    . /tmp/rust_target.env && \
    cargo build --release --locked --no-default-features --features "$CARGO_FEATURES" --target "$RUST_TARGET" && \
    rm -rf src

# Copy actual source code
COPY src ./src

# Build the actual application (dependencies are cached)
RUN . /tmp/rust_target.env && \
    cargo build --release --locked --no-default-features --features "$CARGO_FEATURES" --target "$RUST_TARGET" && \
    mkdir -p /build/output && \
    cp "/build/target/$RUST_TARGET/release/mariadb_exporter" /build/output/

# Runtime stage - using distroless for minimal attack surface
# Distroless images contain only your application and runtime dependencies
# No shell, package manager, or other unnecessary tools
FROM gcr.io/distroless/static-debian13:nonroot

# Copy binary from builder
COPY --from=builder --chmod=755 /build/output/mariadb_exporter /usr/local/bin/mariadb_exporter

# Default environment variables
# Note: Override MARIADB_EXPORTER_DSN to point to your actual MariaDB instance
ENV MARIADB_EXPORTER_PORT="9306"

# Optional: bind address. The default is [::], which also accepts IPv4 where the host
# maps IPv4 onto IPv6 sockets (the usual setting), or 0.0.0.0 if [::] cannot be bound.
# ENV MARIADB_EXPORTER_LISTEN="0.0.0.0"

# TLS:
# - To MariaDB: set it in the DSN (ssl-mode, ssl-ca, ssl-cert, ssl-key), for example
#   mysql://user:password@host/mysql?ssl-mode=VERIFY_IDENTITY&ssl-ca=/certs/ca.pem
# - The metrics endpoint is plain HTTP; the exporter has no option for serving HTTPS.
#   Put a TLS-terminating proxy in front of it if the scrape must be encrypted.

# Optional: leave databases out of the table metrics (--collector.schema,
# --collector.auto_increment, --collector.index_usage) and the top statement digests
# (--collector.statements);
# names are exact and case-sensitive
# ENV MARIADB_EXPORTER_EXCLUDE_DATABASES="staging,scratch"

# Optional: fixed value for the `server` label of mariadb_version_num
# (default: host:port:database as the server reports them)
# ENV MARIADB_EXPORTER_SERVER_LABEL="production-db-01"

# Default port (can be overridden with MARIADB_EXPORTER_PORT)
EXPOSE 9306

# Note: No built-in HEALTHCHECK in distroless images (no shell/wget/curl)
# Use external health checks instead:
# - Kubernetes: livenessProbe with httpGet on /livez (does not touch MariaDB),
#   readinessProbe with httpGet on /health (checks MariaDB). Give the readiness probe
#   timeoutSeconds: 3 or more: /health gives MariaDB two seconds before it answers 503,
#   and the default of one second cuts that off. Do not use /health for liveness: it
#   answers 503 while the database is down and the container would be restarted.
# - Docker Compose: a healthcheck runs inside the image, which has no wget/curl;
#   request /livez or /health from the host instead
# - Prometheus: Scraping /metrics already monitors availability

ENTRYPOINT ["/usr/local/bin/mariadb_exporter"]
