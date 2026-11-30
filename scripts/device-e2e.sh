#!/usr/bin/env bash
# End-to-end test for browser access (spec v2, task_10): a real
# `vrspi device connect` and the server's own tunnel against the local relay v2
# (scripts/dev-relay.sh). Fully isolated: own config, state, sockets and port.
# Checks key permissions, a browser session, relay restart, web-side revoke,
# reconnect, and disconnect. Exit 0 = pass. KEEP=1 keeps the temp dir.
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
BIN=${VRSPI_BIN:-$REPO/target/debug/vrspi}
T=$(mktemp -d /tmp/vba.XXXX)
P=${PORT:-8793}
RELAY_DIR=$T/relay
cleanup() {
  run_vrspi server stop >/dev/null 2>&1
  [ -n "${RELAY_PID:-}" ] && kill "$RELAY_PID" 2>/dev/null
  wait 2>/dev/null
  if [ "${KEEP:-0}" = 1 ]; then echo "kept $T"; else rm -rf "$T"; fi
}
run_vrspi() {
  env -i HOME="$HOME" PATH="$PATH" USER="$USER" SHELL=/bin/sh TERM=xterm-256color \
    XDG_CONFIG_HOME="$T/cfg" XDG_STATE_HOME="$T/state" VRSPI_SOCKET_PATH="$T/api.sock" \
    VRSPI_RELAY_URL="http://127.0.0.1:$P" VRSPI_RELAY_DEV_BEARER=dev-only "$BIN" "$@"
}
relay() { "$REPO/scripts/dev-relay.sh" --dir "$RELAY_DIR" "$@"; }
trap cleanup EXIT
step() { printf '%-4s %s\n' "$1" "$2"; }
fail=0

mkdir -p "$T/cfg" "$T/state"
relay serve --port "$P" --bin "$BIN" >"$T/relay.out" 2>&1 &
RELAY_PID=$!
for _ in $(seq 1 100); do curl -s -o /dev/null "http://127.0.0.1:$P/" && break; sleep 0.2; done
run_vrspi server >"$T/server.out" 2>&1 &
for _ in $(seq 1 100); do [ -e "$T/api-client.sock" ] && break; sleep 0.2; done
if [ -e "$T/api-client.sock" ] && run_vrspi workspace create --cwd "$T" --label e2e --focus >/dev/null 2>&1; then
  step ok "isolated server with one shell; relay on :$P"
else
  step FAIL "server or relay did not start"; tail -5 "$T/server.out" "$T/relay.out"; exit 1
fi

echo "--- vrspi device connect"
run_vrspi device connect --name e2e-mac; code=$?
[ $code -eq 0 ] && step ok "device connect exit 0" || { step FAIL "device connect exit $code"; fail=1; }

echo "--- vrspi device status"
out=$(run_vrspi device status); code=$?; echo "$out"
[ $code -eq 0 ] && echo "$out" | grep -q "^Online" && step ok "status online" || { step FAIL "status not online (exit $code)"; fail=1; }

perms=$(stat -f "%Sp" "$T/cfg/herdr-dev/browser-access" 2>/dev/null || stat -f "%Sp" "$T/cfg/herdr/browser-access" 2>/dev/null)
tperm=$(stat -f "%Sp" "$T"/cfg/*/browser-access/device-token 2>/dev/null)
[ "$perms" = "drwx------" ] && [ "$tperm" = "-rw-------" ] && step ok "key dir $perms, key $tperm" || { step FAIL "permissions dir=$perms key=$tperm"; fail=1; }
grep -rq "vdt_" "$T"/cfg/*/browser-access.json "$T"/cfg/*/browser-access-status.json 2>/dev/null && { step FAIL "token leaked into a plain file"; fail=1; } || step ok "token only in the private key file"
grep -q "vdt_" "$T/server.out" "$T/relay.out" && { step FAIL "token in logs"; fail=1; } || step ok "no token in server or relay output"

echo "--- browser session through /attach"
relay attach --timeout 20; code=$?
[ $code -eq 0 ] && step ok "a shell answered through the device tunnel" || { step FAIL "attach exit $code"; fail=1; }

status_of() { python3 -c "import json,glob;print(json.load(open(glob.glob('$T/cfg/*/browser-access-status.json')[0]))['status'])" 2>/dev/null; }
wait_status() { for _ in $(seq 1 ${2:-60}); do [ "$(status_of)" = "$1" ] && return 0; sleep 0.5; done; return 1; }

echo "--- relay restart: the tunnel comes back by itself"
kill "$RELAY_PID" 2>/dev/null; wait "$RELAY_PID" 2>/dev/null
wait_status connecting 40 || wait_status error 40
relay serve --port "$P" --bin "$BIN" --keep >>"$T/relay.out" 2>&1 &
RELAY_PID=$!
wait_status online 140 && step ok "reconnected after the relay restarted" || { step FAIL "no reconnect, status $(status_of)"; fail=1; }
relay attach --timeout 20 >/dev/null 2>&1 && step ok "browser session works again after the restart" || { step FAIL "attach after restart"; fail=1; }

echo "--- revoked from the web side"
DEVICE=$(python3 -c "import json,glob;print(json.load(open(glob.glob('$T/cfg/*/browser-access.json')[0]))['device_id'])")
curl -s -o /dev/null -w "DELETE %{http_code}\n" -X DELETE "http://127.0.0.1:$P/api/devices/$DEVICE"
wait_status revoked 20 && step ok "status revoked after the web-side removal" || { step FAIL "status after revoke: $(status_of)"; fail=1; }
sleep 8
[ "$(status_of)" = revoked ] && step ok "a revoked device does not reconnect on its own" || { step FAIL "status changed to $(status_of) after revoke"; fail=1; }
out=$(run_vrspi device status); echo "$out" | grep -q "turned off" && step ok "status tells the user to run device connect" || { step FAIL "revoked status text: $out"; fail=1; }

echo "--- connect again after revoke, then disconnect"
run_vrspi device connect --name e2e-mac >/dev/null; wait_status online 30 && step ok "connect again brings it back" || { step FAIL "reconnect after revoke: $(status_of)"; fail=1; }

echo "--- vrspi device disconnect"
run_vrspi device disconnect; code=$?
[ $code -eq 0 ] && step ok "disconnect exit 0" || { step FAIL "disconnect exit $code"; fail=1; }
sleep 4
run_vrspi device status >/dev/null; s=$?
ls "$T"/cfg/*/browser-access/device-token >/dev/null 2>&1 && { step FAIL "token still on disk"; fail=1; } || step ok "token deleted"
relay attach --timeout 5 >/dev/null 2>&1 && { step FAIL "browser can still attach after disconnect"; fail=1; } || step ok "no browser session possible after disconnect"
st=$(python3 -c "import json,glob;print(json.load(open(glob.glob('$T/cfg/*/browser-access-status.json')[0]))['status'])" 2>/dev/null)
[ "$st" = off ] && step ok "server reports status off" || { step FAIL "status after disconnect: $st"; fail=1; }

[ $fail -eq 0 ] && echo "E2E PASSED" || { echo "E2E FAILED"; echo "--- server log"; grep -i -E "browser|tunnel|device" "$T/server.out" | tail -15; echo "--- relay log"; tail -15 "$T/relay.out"; }
exit $fail
