#!/usr/bin/env bash
# Scans the app's web UI and two HTTP routes with ZAP in Docker; reports go to target/zap/.
#
#   scripts/security/zap/run.sh                      builds the app, then scans
#   MQB_BIN=/path/to/mq-bridge-app scripts/...       scans another binary, without a build
#
# Exit status: 0 clean, non-zero on a High alert, a warning level alert or a failed job.
set -euo pipefail
cd "$(dirname "$0")/../../.."
here=scripts/security/zap
out=target/zap
image=${ZAP_IMAGE:-zaproxy/zap-stable}
bin=${MQB_BIN:-}

mkdir -p "$out"
chmod a+rwx "$out"
# Without MQB_BIN the scan is of this tree: an existing build may be stale, cargo knows.
if [ -z "$bin" ]; then
  cargo build --manifest-path apps/mq-bridge-app/Cargo.toml -p mq-bridge-app
  bin=target/debug/mq-bridge-app
fi

# Docker Desktop reaches the host's loopback through host.docker.internal; Linux needs the
# host's network for that. The UI answers that name only because it is allowed here.
if [ "$(uname)" = Linux ]; then
  network=(--network host)
  host=127.0.0.1
else
  network=()
  host=host.docker.internal
fi

# The UI saves its configuration, and the active scan posts to it: it gets a copy.
cp "$here/config.yaml" "$out/config.yaml"
MQB_UI_ALLOWED_HOSTS=$host "$bin" --no-metrics --config "$out/config.yaml" >"$out/app.log" 2>&1 &
app=$!
trap 'status=$?; kill "$app" 2>/dev/null; wait "$app" 2>/dev/null; exit "$status"' EXIT

# The app must still run and hold the port alone: a route that fails to start leaves the UI up,
# and an older instance would answer on the same port, which `SO_REUSEPORT` even lets both bind.
owns() { [ "$(lsof -nP -t -iTCP:"$1" -sTCP:LISTEN 2>/dev/null | sort -u)" = "$app" ]; }
answers() {
  kill -0 "$app" 2>/dev/null && owns "$1" && curl -s -m 2 -o /dev/null "http://127.0.0.1:$1/"
}
for port in 19081 19082 19083; do
  for _ in $(seq 1 60); do
    answers "$port" && break
    sleep 0.5
  done
  answers "$port" || {
    echo "the app does not run, hold or answer port $port, see $out/app.log" >&2
    exit 1
  }
done

docker run --rm ${network[@]+"${network[@]}"} -e ZAP_HOST="$host" \
  -v "$PWD/$here:/zap/wrk/plan:ro" -v "$PWD/$out:/zap/wrk/out:rw" \
  "$image" zap.sh -cmd -autorun /zap/wrk/plan/zap.yaml
