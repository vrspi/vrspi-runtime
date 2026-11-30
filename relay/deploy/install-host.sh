#!/usr/bin/env bash
#
# Host preparation for Vrspi Relay v2 (outbound WSS device tunnel, no SSH).
# Run as root on the relay box:
#   sudo bash ./install-host.sh
#
# Idempotent:
#   1. Ensures an unprivileged `vrspi-relay` system account exists (no shell,
#      no home directory, no SSH keys) for the container UID/GID.
#   2. Retires the v1 `vrspi-tunnel` SSH Match block, tmpfiles entry, socket
#      directory, and system user when upgrading from v1.
#   3. Atomically stages `vrspi_relay.py` and `relay/static/` into
#      `/opt/vrspi-relay` and installs a SHA-256-verified Linux `vrspi` client.
#
# Does NOT edit `/usr/local/nginx/nginx.conf` directly; use `deploy-v2.sh` or
# `insert-nginx-block.py --replace` so nginx validation and neighbour checks
# run alongside it.
set -euo pipefail

RELAY_USER="${VRSPI_RELAY_SYSUSER:-vrspi-relay}"
LEGACY_TUNNEL_USER="${VRSPI_LEGACY_TUNNEL_USER:-vrspi-tunnel}"
INSTALL_DIR="${VRSPI_RELAY_INSTALL_DIR:-/opt/vrspi-relay}"
SSHD_CONFIG="${VRSPI_SSHD_CONFIG:-/etc/ssh/sshd_config}"
SSHD_BIN="${VRSPI_SSHD_BIN:-/usr/sbin/sshd}"
LEGACY_TMPFILES="${VRSPI_LEGACY_TMPFILES:-/etc/tmpfiles.d/vrspi-relay.conf}"
LEGACY_RUN_DIR="${VRSPI_LEGACY_RUN_DIR:-/run/vrspi}"
LEGACY_AUTH_DIR="${VRSPI_LEGACY_AUTH_DIR:-/etc/ssh/vrspi-tunnel}"
CLIENT_VERSION="${VRSPI_RELAY_CLIENT_VERSION:-0.9.7}"

# Pinned SHA-256 digests for the released Linux `vrspi` client binary.
SHA256_X86_64="${VRSPI_SHA256_X86_64:-6119a186cd4813a37cbf6fc578d71af635293e6340e0f585af0018447556cf88}"
SHA256_AARCH64="${VRSPI_SHA256_AARCH64:-eb926bfd8f36bfb727ae955e79064b128a96680840cd05b45b9fbbfec3f26bd3}"

[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

case "$(uname -m)" in
  x86_64)  ASSET=vrspi-linux-x86_64;  WANT=$SHA256_X86_64 ;;
  aarch64) ASSET=vrspi-linux-aarch64; WANT=$SHA256_AARCH64 ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

# 1. Unprivileged account that owns the relay process and its tmpfs sockets.
if ! id -u "$RELAY_USER" >/dev/null 2>&1; then
  useradd --system --no-create-home --home-dir /nonexistent \
          --shell /usr/sbin/nologin "$RELAY_USER"
fi

# 2. Remove v1 SSH tunnel artifacts (`Match User vrspi-tunnel`, tmpfiles, sockets).
if [ -f "$SSHD_CONFIG" ] && grep -qF "# --- vrspi relay device tunnels ---" "$SSHD_CONFIG"; then
  python3 - "$SSHD_CONFIG" "$LEGACY_TUNNEL_USER" "$SSHD_BIN" <<'PY'
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

sshd_config = Path(sys.argv[1])
tunnel_user = sys.argv[2]
sshd_bin = sys.argv[3]

start_marker = "# --- vrspi relay device tunnels ---"
end_marker = "# --- end vrspi relay device tunnels ---"

original = sshd_config.read_text(encoding="utf-8")
lines = original.splitlines(keepends=True)
out = []
i = 0
while i < len(lines):
    if lines[i].strip() == start_marker:
        if out and out[-1].strip() == "":
            out.pop()
        i += 1
        while i < len(lines):
            cur = lines[i].strip()
            if cur == end_marker:
                i += 1
                break
            if cur.startswith("Match ") and not cur.startswith(f"Match User {tunnel_user}"):
                break
            i += 1
        continue
    out.append(lines[i])
    i += 1

updated = "".join(out)
if updated == original:
    sys.exit(0)

fd, candidate_str = tempfile.mkstemp(prefix=".sshd_config.", dir=str(sshd_config.parent))
candidate = Path(candidate_str)
try:
    with open(fd, "w", encoding="utf-8") as handle:
        handle.write(updated)
    candidate.chmod(sshd_config.stat().st_mode & 0o777)
    subprocess.run([sshd_bin, "-t", "-f", str(candidate)], check=True)
    backup = sshd_config.with_name(f"{sshd_config.name}.bak-{time.strftime('%Y-%m-%d-%H%M%S')}")
    shutil.copy2(sshd_config, backup)
    candidate.replace(sshd_config)
except BaseException:
    candidate.unlink(missing_ok=True)
    raise
PY
  "$SSHD_BIN" -t -f "$SSHD_CONFIG"
  if [ "${VRSPI_SKIP_SYSTEMCTL:-0}" != "1" ]; then
    systemctl reload ssh 2>/dev/null || systemctl reload sshd
  fi
fi

rm -f "$LEGACY_TMPFILES"
rm -rf "$LEGACY_RUN_DIR" "$LEGACY_AUTH_DIR"
if [ "${VRSPI_SKIP_USERDEL:-0}" != "1" ] && id -u "$LEGACY_TUNNEL_USER" >/dev/null 2>&1; then
  pkill -u "$LEGACY_TUNNEL_USER" 2>/dev/null || true
  userdel "$LEGACY_TUNNEL_USER" 2>/dev/null || true
  rm -rf "/home/$LEGACY_TUNNEL_USER"
fi

# 3. Stage relay v2 code, static UI, and digest-verified `vrspi` client binary.
install -d -m 0755 "$INSTALL_DIR" "$INSTALL_DIR/bin"
RELAY_OWNER="${SUDO_USER:-root}"
RELAY_SRC="$(dirname "$0")/vrspi_relay.py"
[ -f "$RELAY_SRC" ] || RELAY_SRC="$(dirname "$0")/../vrspi_relay.py"
install -o "$RELAY_OWNER" -g root -m 0644 "$RELAY_SRC" "$INSTALL_DIR/vrspi_relay.py"

STATIC_SRC="$(dirname "$0")/static"
[ -f "$STATIC_SRC/index.html" ] || STATIC_SRC="$(dirname "$0")/../static"
if [ ! -f "$STATIC_SRC/index.html" ]; then
  echo "missing static/index.html beside install-host.sh" >&2
  exit 1
fi
rm -rf "$INSTALL_DIR/static.new" "$INSTALL_DIR/static.old"
cp -R "$STATIC_SRC" "$INSTALL_DIR/static.new"
chown -R "$RELAY_OWNER:root" "$INSTALL_DIR/static.new"
find "$INSTALL_DIR/static.new" -type d -exec chmod 0755 {} +
find "$INSTALL_DIR/static.new" -type f -exec chmod 0644 {} +
if [ -d "$INSTALL_DIR/static" ]; then
  mv "$INSTALL_DIR/static" "$INSTALL_DIR/static.old"
fi
mv "$INSTALL_DIR/static.new" "$INSTALL_DIR/static"
rm -rf "$INSTALL_DIR/static.old"

if [ "${VRSPI_SKIP_BINARY_DOWNLOAD:-0}" != "1" ]; then
  CURRENT_SHA=""
  if [ -x "$INSTALL_DIR/bin/vrspi" ]; then
    CURRENT_SHA="$(sha256sum "$INSTALL_DIR/bin/vrspi" | cut -d' ' -f1)"
  fi
  if [ "$CURRENT_SHA" != "$WANT" ]; then
    URL="https://vrspi.com/runtime/releases/v${CLIENT_VERSION}/${ASSET}"
    TMP="$(mktemp)"
    curl -fSL --retry 3 -o "$TMP" "$URL"
    GOT="$(sha256sum "$TMP" | cut -d' ' -f1)"
    if [ "$GOT" != "$WANT" ]; then
      rm -f "$TMP"
      echo "digest mismatch for $URL" >&2
      echo "  expected $WANT" >&2
      echo "  got      $GOT" >&2
      exit 1
    fi
    install -o root -g root -m 0755 "$TMP" "$INSTALL_DIR/bin/vrspi"
    rm -f "$TMP"
  fi
fi

cat > "$INSTALL_DIR/relay.env" <<EOF
VRSPI_RELAY_UID=$(id -u "$RELAY_USER")
VRSPI_RELAY_GID=$(id -g "$RELAY_USER")
EOF
chmod 0644 "$INSTALL_DIR/relay.env"

echo
echo "host ready (Relay v2, SSH tunnel removed)."
echo "  relay account  : $RELAY_USER ($(id -u "$RELAY_USER"):$(id -g "$RELAY_USER"))"
echo "  relay files    : $INSTALL_DIR"
echo "  client version : $CLIENT_VERSION ($ASSET, digest verified)"
echo
echo "next: configure-keycloak-audience.sh, docker compose --env-file relay.env up -d, then nginx-app-vrspi-443.conf."
