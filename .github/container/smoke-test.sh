#!/usr/bin/env bash
set -euo pipefail
image=${1:?Expected an image tag}
version=${2:?Expected a release version}
engine=${CONTAINER_ENGINE:-docker}
options=(--rm --read-only --network=none --cap-drop=ALL --security-opt=no-new-privileges)

user="$("$engine" image inspect --format '{{.Config.User}}' "$image")"
[[ "$user" == 65532:65532 ]] || { echo "Expected a non-root image, got user '$user'." >&2; exit 1; }

actual="$("$engine" run "${options[@]}" "$image" -V)"
[[ "$actual" == "mariadb_exporter $version" ]] || { echo "Unexpected image version: $actual" >&2; exit 1; }
long="$("$engine" run "${options[@]}" "$image" --version)"
grep -Fxq 'telemetry: disabled' <<<"$long" ||
    { echo "The image must hold the build without telemetry: $long" >&2; exit 1; }
help="$("$engine" run "${options[@]}" "$image" --help)"
grep -Fq -- '--collector.default' <<<"$help"
echo "$actual runs as $user without telemetry."
