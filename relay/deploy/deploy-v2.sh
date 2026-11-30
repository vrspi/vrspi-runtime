#!/usr/bin/env bash
#
# Full Relay v2 rollout with pre-flight checks, atomic backup snapshot,
# Keycloak audience mapper setup, SSH removal, nginx update, and live smoke
# checks. Pair with `rollback-v2.sh` for 1-command restoration.
#
# Usage (run ONLY after task_d and task_10 are verified and host approves):
#   sudo bash ./deploy-v2.sh
#
set -euo pipefail
cd "$(dirname "$0")"

[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }

INSTALL_DIR="${VRSPI_RELAY_INSTALL_DIR:-/opt/vrspi-relay}"
NGINX_CONF="${NGINX_CONF:-/usr/local/nginx/nginx.conf}"
NGINX_CONTAINER="${NGINX_CONTAINER:-nginx_reverse_proxy}"
SSHD_CONFIG="${VRSPI_SSHD_CONFIG:-/etc/ssh/sshd_config}"
BACKUP_ROOT="${VRSPI_BACKUP_ROOT:-/var/backups/vrspi-relay}"
STAMP="$(date +%Y-%m-%d-%H%M%S)"
SNAPSHOT="$BACKUP_ROOT/v2-$STAMP"
HOST="${VRSPI_APP_HOST:-app.vrspi.com}"

echo "== 1/7 pre-flight checks =="
for required in ./install-host.sh ./docker-compose.yml ./nginx-app-vrspi-443.conf \
                ./insert-nginx-block.py ./configure-keycloak-audience.sh ./check-neighbours.sh; do
  [ -f "$required" ] || { echo "missing deploy file: $required" >&2; exit 1; }
done
RELAY_PY="./vrspi_relay.py"
[ -f "$RELAY_PY" ] || RELAY_PY="../vrspi_relay.py"
[ -f "$RELAY_PY" ] || { echo "missing vrspi_relay.py" >&2; exit 1; }
STATIC_DIR="./static"
[ -f "$STATIC_DIR/index.html" ] || STATIC_DIR="../static"
[ -f "$STATIC_DIR/index.html" ] || { echo "missing static/index.html" >&2; exit 1; }
[ -f "$INSTALL_DIR/oauth2-proxy.env" ] || { echo "missing $INSTALL_DIR/oauth2-proxy.env" >&2; exit 1; }
test -s /usr/local/nginx/certs/app-vrspi.crt || { echo "missing /usr/local/nginx/certs/app-vrspi.crt" >&2; exit 1; }
test -s /usr/local/nginx/certs/app-vrspi.key || { echo "missing /usr/local/nginx/certs/app-vrspi.key" >&2; exit 1; }

for container in "$NGINX_CONTAINER" vrspi-keycloak; do
  state="$(docker inspect -f '{{.State.Status}}' "$container" 2>/dev/null | tr -d '\r\n' || true)"
  [ "$state" = "running" ] || { echo "$container is '${state:-missing}', expected running" >&2; exit 1; }
done

echo "== 2/7 snapshot pre-v2 state -> $SNAPSHOT =="
install -d -m 0700 "$SNAPSHOT" "$SNAPSHOT/opt-vrspi-relay"
cp -p "$NGINX_CONF" "$SNAPSHOT/nginx.conf"
[ -f "$SSHD_CONFIG" ] && cp -p "$SSHD_CONFIG" "$SNAPSHOT/sshd_config"
[ -f /etc/tmpfiles.d/vrspi-relay.conf ] && cp -p /etc/tmpfiles.d/vrspi-relay.conf "$SNAPSHOT/vrspi-relay.tmpfiles.conf"
if id -u vrspi-tunnel >/dev/null 2>&1; then
  printf 'TUNNEL_UID=%s\nTUNNEL_GID=%s\n' "$(id -u vrspi-tunnel)" "$(id -g vrspi-tunnel)" > "$SNAPSHOT/vrspi-tunnel.ids"
fi
for keyfile in /home/vrspi-tunnel/.ssh/authorized_keys /etc/ssh/vrspi-tunnel/authorized_keys; do
  if [ -f "$keyfile" ]; then
    cp -p "$keyfile" "$SNAPSHOT/authorized_keys"
    break
  fi
done
if [ -d "$INSTALL_DIR" ]; then
  # Copy everything except oauth2-proxy.env (kept in place untouched, though
  # backed up mode 0600 inside the root-only snapshot dir as well).
  cp -a "$INSTALL_DIR/." "$SNAPSHOT/opt-vrspi-relay/"
fi
OLD_COMPOSE_DIR="$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' vrspi-relay 2>/dev/null | tr -d '\r\n' || true)"
if [ -n "$OLD_COMPOSE_DIR" ] && [ -f "$OLD_COMPOSE_DIR/docker-compose.yml" ]; then
  cp -p "$OLD_COMPOSE_DIR/docker-compose.yml" "$SNAPSHOT/previous-docker-compose.yml"
  printf '%s\n' "$OLD_COMPOSE_DIR" > "$SNAPSHOT/previous-compose-dir.txt"
fi
if docker ps -a --format '{{.Names}}' | grep -qx vrspi-relay; then
  docker cp vrspi-relay:/var/lib/vrspi-relay/devices.json "$SNAPSHOT/devices.json" >/dev/null 2>&1 || true
fi
if bash ./configure-keycloak-audience.sh --status >/dev/null 2>&1; then
  printf '1\n' > "$SNAPSHOT/mapper_existed"
else
  printf '0\n' > "$SNAPSHOT/mapper_existed"
fi
ln -sfn "$SNAPSHOT" "$BACKUP_ROOT/v2-latest"
echo "  snapshot ready ($BACKUP_ROOT/v2-latest)"

echo "== 3/7 Keycloak vrspi-cli audience mapper ([R1]) =="
bash ./configure-keycloak-audience.sh --apply

echo "== 4/7 stop old relay containers before retiring vrspi-tunnel =="
if [ -n "$OLD_COMPOSE_DIR" ] && [ -f "$OLD_COMPOSE_DIR/docker-compose.yml" ]; then
  (cd "$OLD_COMPOSE_DIR" && docker compose --env-file "$INSTALL_DIR/relay.env" down --remove-orphans) \
    || docker rm -f vrspi-relay-auth vrspi-relay >/dev/null 2>&1 || true
else
  docker rm -f vrspi-relay-auth vrspi-relay >/dev/null 2>&1 || true
fi

echo "== 5/7 host preparation & Relay v2 containers =="
bash ./install-host.sh
install -m 0644 ./docker-compose.yml "$INSTALL_DIR/docker-compose.yml"
(cd "$INSTALL_DIR" && docker compose --env-file "$INSTALL_DIR/relay.env" up -d --remove-orphans)

for container in vrspi-relay vrspi-relay-auth; do
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    state="$(docker inspect -f '{{.State.Status}}' "$container" 2>/dev/null | tr -d '\r\n' || true)"
    [ "$state" = "running" ] && break
    sleep 1
  done
  [ "${state:-}" = "running" ] || {
    echo "$container failed to stay running; run: sudo bash ./rollback-v2.sh" >&2
    exit 1
  }
done

echo "== 6/7 nginx :443 block update & reload =="
NGINX_CONF="$NGINX_CONF" NGINX_CONTAINER="$NGINX_CONTAINER" \
  python3 ./insert-nginx-block.py --replace ./nginx-app-vrspi-443.conf "vrspi-relay-443"
docker exec "$NGINX_CONTAINER" nginx -s reload

echo "== 7/7 post-deploy verification =="
root_code="$(curl -s -o /dev/null -m 15 -w '%{http_code}' "https://$HOST/")"
[ "$root_code" = "302" ] || {
  echo "expected 302 on https://$HOST/, got $root_code; run: sudo bash ./rollback-v2.sh" >&2
  exit 1
}
origin_code="$(curl -s -o /dev/null -m 15 -w '%{http_code}' -H 'Origin: https://evil.example' "https://$HOST/api/devices/tunnel")"
[ "$origin_code" = "403" ] || {
  echo "expected 403 on cross-origin /api/devices/tunnel, got $origin_code; run: sudo bash ./rollback-v2.sh" >&2
  exit 1
}
no_ws_code="$(curl -s -o /dev/null -m 15 -w '%{http_code}' "https://$HOST/api/devices/tunnel")"
[ "$no_ws_code" = "400" ] || {
  echo "expected 400 from relay on plain GET /api/devices/tunnel (skip-auth-route active), got $no_ws_code; run: sudo bash ./rollback-v2.sh" >&2
  exit 1
}
bash ./check-neighbours.sh || {
  echo "neighbour health check failed; run: sudo bash ./rollback-v2.sh" >&2
  exit 1
}

echo
echo "Relay v2 deployed and verified."
echo "  snapshot / rollback : sudo bash $(pwd)/rollback-v2.sh"
echo "  https://$HOST/                      -> $root_code"
echo "  /api/devices/tunnel (with Origin)   -> $origin_code"
echo "  /api/devices/tunnel (skip-auth GET) -> $no_ws_code"
