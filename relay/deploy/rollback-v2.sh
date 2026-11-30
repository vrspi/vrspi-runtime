#!/usr/bin/env bash
#
# One-command rollback for `deploy-v2.sh`.
# Restores the pre-v2 relay files, compose stack, nginx config, legacy SSH
# tunnel state (if present in the snapshot), and Keycloak mapper state.
#
# Usage:
#   sudo bash ./rollback-v2.sh [snapshot_dir]
#
set -euo pipefail
cd "$(dirname "$0")"

[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }

SNAPSHOT="${1:-${VRSPI_BACKUP_ROOT:-/var/backups/vrspi-relay}/v2-latest}"
INSTALL_DIR="${VRSPI_RELAY_INSTALL_DIR:-/opt/vrspi-relay}"
NGINX_CONF="${NGINX_CONF:-/usr/local/nginx/nginx.conf}"
NGINX_CONTAINER="${NGINX_CONTAINER:-nginx_reverse_proxy}"
SSHD_CONFIG="${VRSPI_SSHD_CONFIG:-/etc/ssh/sshd_config}"
SSHD_BIN="${VRSPI_SSHD_BIN:-/usr/sbin/sshd}"

[ -d "$SNAPSHOT" ] || { echo "snapshot not found: $SNAPSHOT" >&2; exit 1; }
[ -f "$SNAPSHOT/nginx.conf" ] || { echo "incomplete snapshot (missing nginx.conf): $SNAPSHOT" >&2; exit 1; }

echo "== 1/6 stopping Relay v2 containers =="
if [ -f "$INSTALL_DIR/docker-compose.yml" ] && [ -f "$INSTALL_DIR/relay.env" ]; then
  (cd "$INSTALL_DIR" && docker compose --env-file "$INSTALL_DIR/relay.env" down --remove-orphans) \
    || docker rm -f vrspi-relay-auth vrspi-relay vrspi-relay-init >/dev/null 2>&1 || true
else
  docker rm -f vrspi-relay-auth vrspi-relay vrspi-relay-init >/dev/null 2>&1 || true
fi

echo "== 2/6 restoring legacy SSH tunnel account & sshd_config (if snapped) =="
if [ -f "$SNAPSHOT/vrspi-tunnel.ids" ]; then
  # shellcheck disable=SC1090
  . "$SNAPSHOT/vrspi-tunnel.ids"
  if ! getent group vrspi-tunnel >/dev/null 2>&1; then
    groupadd --system -g "$TUNNEL_GID" vrspi-tunnel 2>/dev/null || groupadd --system vrspi-tunnel
  fi
  if ! id -u vrspi-tunnel >/dev/null 2>&1; then
    useradd --system -u "$TUNNEL_UID" -g vrspi-tunnel --create-home \
            --home-dir /home/vrspi-tunnel --shell /usr/sbin/nologin vrspi-tunnel 2>/dev/null \
      || useradd --system -g vrspi-tunnel --create-home \
                 --home-dir /home/vrspi-tunnel --shell /usr/sbin/nologin vrspi-tunnel
  fi
fi
if [ -f "$SNAPSHOT/vrspi-relay.tmpfiles.conf" ]; then
  cp -p "$SNAPSHOT/vrspi-relay.tmpfiles.conf" /etc/tmpfiles.d/vrspi-relay.conf
  if [ "${VRSPI_SKIP_SYSTEMCTL:-0}" != "1" ]; then
    systemd-tmpfiles --create /etc/tmpfiles.d/vrspi-relay.conf || true
  fi
fi
if [ -f "$SNAPSHOT/sshd_config" ]; then
  if grep -q "/etc/ssh/vrspi-tunnel/authorized_keys" "$SNAPSHOT/sshd_config" && [ -f "$SNAPSHOT/authorized_keys" ]; then
    install -d -o root -g vrspi-tunnel -m 0750 /etc/ssh/vrspi-tunnel
    install -o root -g vrspi-tunnel -m 0640 "$SNAPSHOT/authorized_keys" /etc/ssh/vrspi-tunnel/authorized_keys
  elif [ -f "$SNAPSHOT/authorized_keys" ] && id -u vrspi-tunnel >/dev/null 2>&1; then
    install -d -o vrspi-tunnel -g vrspi-tunnel -m 0700 /home/vrspi-tunnel/.ssh
    install -o vrspi-tunnel -g vrspi-tunnel -m 0600 "$SNAPSHOT/authorized_keys" /home/vrspi-tunnel/.ssh/authorized_keys
  fi
  "$SSHD_BIN" -t -f "$SNAPSHOT/sshd_config"
  cp -p "$SNAPSHOT/sshd_config" "$SSHD_CONFIG"
  if [ "${VRSPI_SKIP_SYSTEMCTL:-0}" != "1" ]; then
    systemctl reload ssh 2>/dev/null || systemctl reload sshd
  fi
fi

echo "== 3/6 restoring $INSTALL_DIR =="
if [ -d "$SNAPSHOT/opt-vrspi-relay" ]; then
  rm -rf "$INSTALL_DIR/static" "$INSTALL_DIR/docker-compose.yml"
  cp -a "$SNAPSHOT/opt-vrspi-relay/." "$INSTALL_DIR/"
fi

echo "== 4/6 starting previous relay compose stack =="
PREV_DIR=""
[ -f "$SNAPSHOT/previous-compose-dir.txt" ] && PREV_DIR="$(cat "$SNAPSHOT/previous-compose-dir.txt")"
if [ -n "$PREV_DIR" ] && [ -f "$SNAPSHOT/previous-docker-compose.yml" ]; then
  install -d -m 0755 "$PREV_DIR"
  cp -p "$SNAPSHOT/previous-docker-compose.yml" "$PREV_DIR/docker-compose.yml"
  (cd "$PREV_DIR" && docker compose --env-file "$INSTALL_DIR/relay.env" up -d --remove-orphans)
elif [ -f "$INSTALL_DIR/docker-compose.yml" ]; then
  (cd "$INSTALL_DIR" && docker compose --env-file "$INSTALL_DIR/relay.env" up -d --remove-orphans)
fi

echo "== 5/6 restoring nginx.conf & reloading =="
cp -p "$NGINX_CONF" "${NGINX_CONF}.bak-before-v2-rollback-$(date +%Y-%m-%d-%H%M%S)"
cp -p "$SNAPSHOT/nginx.conf" "$NGINX_CONF"
if [ "${SKIP_NGINX_TEST:-0}" != "1" ]; then
  docker exec "$NGINX_CONTAINER" nginx -t
  docker exec "$NGINX_CONTAINER" nginx -s reload
fi

echo "== 6/6 restoring Keycloak mapper state & checking neighbours =="
if [ -f "$SNAPSHOT/mapper_existed" ] && [ "$(cat "$SNAPSHOT/mapper_existed")" = "0" ]; then
  bash ./configure-keycloak-audience.sh --remove || true
fi
if [ "${SKIP_NGINX_TEST:-0}" != "1" ]; then
  bash ./check-neighbours.sh
fi

echo "rolled back Relay v2 using snapshot $SNAPSHOT"
