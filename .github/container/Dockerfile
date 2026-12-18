# The release image: the static musl binary from the release archives on distroless,
# which adds CA certificates and time zone data to an otherwise empty image.
# Containerfile (at the repository root) builds from source instead, for local use.
FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5

ARG TARGETARCH
COPY --chmod=0555 linux/${TARGETARCH}/mariadb_exporter /usr/local/bin/mariadb_exporter
ENV MARIADB_EXPORTER_PORT=9306
EXPOSE 9306
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/mariadb_exporter"]
