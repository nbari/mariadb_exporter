# The release image: the static musl binary from the release archives on distroless,
# which adds CA certificates and time zone data to an otherwise empty image.
# Containerfile (at the repository root) builds from source instead, for local use.
FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab

ARG TARGETARCH
COPY --chmod=0555 linux/${TARGETARCH}/mariadb_exporter /usr/local/bin/mariadb_exporter
ENV MARIADB_EXPORTER_PORT=9306
EXPOSE 9306
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/mariadb_exporter"]
