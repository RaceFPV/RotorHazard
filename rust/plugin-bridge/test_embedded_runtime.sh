#!/bin/bash
# End-to-end test of the embedded Python runtime.
#
# Build a binary that carries the payload (rust/tools/build-runtime-bundle.sh,
# then cargo build), then run this. The server must unpack its bundled CPython
# into <data_dir>/plugin-runtime/ and start the bridge with it while the
# server's PATH has no python at all: the only way the fixture plugin can load
# is the embedded runtime. A binary built without the payload fails the first
# assertion on purpose.
#
#   BIN=rust/target/release/rh-server bash rust/plugin-bridge/test_embedded_runtime.sh
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(cd "$HERE/../.." && pwd)" || exit 1
BIN="${BIN:-./rust/target/release/rh-server}"
PY="${PYTHON_BIN:-python3}"
PORT="${EMBEDDED_PORT:-5896}"

DATA=$(mktemp -d "${TMPDIR:-/tmp}/rh-embedded.XXXXXX")
NOPATH=$(mktemp -d "${TMPDIR:-/tmp}/rh-nopath.XXXXXX")   # a PATH with no python in it
SPID=""
cleanup() {
    [ -n "$SPID" ] && kill "$SPID" 2>/dev/null
    wait 2>/dev/null || true
    rm -rf "$DATA" "$NOPATH"
}
fail() {
    echo "FAIL: $*"
    echo "--- server log"; tail -30 "$DATA/server.log" 2>/dev/null
    echo "--- bridge log"; tail -30 "$DATA/plugin-bridge.log" 2>/dev/null
    cleanup
    exit 1
}

mkdir -p "$DATA/plugins"
cp -r "$HERE/tests/fixture_plugin" "$DATA/plugins/"
printf '%s' "{\"SECRETS\":{\"ADMIN_USERNAME\":\"\",\"ADMIN_PASSWORD\":\"\"},\"GENERAL\":{\"HTTP_PORT\":$PORT,\"DEBUG\":false,\"MOCK_NODE_SIGNAL\":\"2\"}}" > "$DATA/config.json"

start_server() {
    rm -f "$DATA/plugin-bridge.log"
    PATH="$NOPATH" RH_DATA_DIR="$DATA" RH_NODES=8 "$BIN" > "$DATA/server.log" 2>&1 &
    SPID=$!
    for _ in $(seq 1 60); do
        sleep 0.5
        curl -sf "http://127.0.0.1:$PORT/api/status" >/dev/null 2>&1 && break
    done
    for _ in $(seq 1 120); do
        sleep 0.5
        grep -q "loaded plugin: fixture_plugin" "$DATA/plugin-bridge.log" 2>/dev/null && break
    done
}

echo "== first start: cold data directory, PATH has no python =="
start_server
grep -q "plugin runtime: unpacked the bundled Python" "$DATA/server.log" \
    || fail "the embedded runtime was not unpacked (was the binary built with the payload?)"
grep -q "plugin bridge: starting 1 plugin(s) with $DATA/plugin-runtime/python/bin/python3" "$DATA/server.log" \
    || fail "the bridge did not start with the bundled interpreter"
grep -q "loaded plugin: fixture_plugin" "$DATA/plugin-bridge.log" \
    || fail "the fixture plugin did not load under the bundled runtime"
echo "PASS: runtime unpacked and the bridge ran on it"

echo "== the unpacked interpreter is usable on its own =="
"$DATA/plugin-runtime/python/bin/python3" --version || fail "the bundled interpreter does not run"
"$DATA/plugin-runtime/python/bin/python3" -c "import socketio, engineio, requests, websocket" \
    || fail "the bundled interpreter cannot import the bridge dependencies"
echo "PASS: bundled interpreter imports socketio/engineio/requests/websocket"

echo "== fixture client (needs python-socketio for the client side only) =="
if "$PY" -c "import socketio, requests" 2>/dev/null; then
    "$PY" "$HERE/tests/fixture_client.py" "http://127.0.0.1:$PORT" || fail "fixture client failed"
else
    echo "SKIP: $PY lacks python-socketio/requests (client step only)"
fi
kill "$SPID" 2>/dev/null; wait "$SPID" 2>/dev/null; SPID=""

echo "== second start: warm data directory must not unpack again =="
start_server
if grep -q "plugin runtime: unpacked" "$DATA/server.log"; then
    fail "the runtime was unpacked again on a warm data directory"
fi
grep -q "plugin runtime: bundled Python at" "$DATA/server.log" \
    || fail "the second start did not find the unpacked runtime"
grep -q "loaded plugin: fixture_plugin" "$DATA/plugin-bridge.log" \
    || fail "the plugin did not load on the second start"
echo "PASS: warm start reused the existing runtime"

cleanup
echo "PASS: embedded Python runtime"
