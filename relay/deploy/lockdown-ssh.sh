#!/usr/bin/env bash
#
# Standalone interim lockdown for the legacy `vrspi-tunnel` SSH user (task_3).
# Use before Relay v2 removes SSH altogether, if approved ahead of v2 deploy:
#   sudo bash ./lockdown-ssh.sh
# Roll back to pre-lockdown state:
#   sudo bash ./lockdown-ssh.sh --rollback
#
set -euo pipefail

[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

TUNNEL_USER="${VRSPI_TUNNEL_USER:-vrspi-tunnel}"
TUNNEL_AUTH_DIR="${VRSPI_TUNNEL_AUTH_DIR:-/etc/ssh/vrspi-tunnel}"
TUNNEL_AUTH_KEYS="$TUNNEL_AUTH_DIR/authorized_keys"
TUNNEL_HOME="${VRSPI_TUNNEL_HOME:-/home/$TUNNEL_USER}"
RUN_ROOT="${VRSPI_RUN_ROOT:-/run/vrspi}"
DEVICE_DIR="$RUN_ROOT/devices"
TMPFILES_CONF="${VRSPI_TMPFILES_CONF:-/etc/tmpfiles.d/vrspi-relay.conf}"
SSHD_CONFIG="${VRSPI_SSHD_CONFIG:-/etc/ssh/sshd_config}"
SSHD_BIN="${VRSPI_SSHD_BIN:-/usr/sbin/sshd}"
BACKUP_DIR="${VRSPI_SSH_LOCKDOWN_BACKUP:-/var/backups/vrspi-relay/ssh-lockdown}"

reload_sshd() {
  "$SSHD_BIN" -t -f "$SSHD_CONFIG"
  if [ "${VRSPI_SKIP_SYSTEMCTL:-0}" != "1" ]; then
    systemctl reload ssh 2>/dev/null || systemctl reload sshd
  fi
}

if [ "${1:-}" = "--rollback" ]; then
  [ -f "$BACKUP_DIR/sshd_config.before" ] || {
    echo "no ssh-lockdown backup found at $BACKUP_DIR" >&2
    exit 1
  }
  "$SSHD_BIN" -t -f "$BACKUP_DIR/sshd_config.before"
  cp -p "$BACKUP_DIR/sshd_config.before" "$SSHD_CONFIG"
  if id -u "$TUNNEL_USER" >/dev/null 2>&1; then
    install -d -o "$TUNNEL_USER" -g "$TUNNEL_USER" -m 0750 "$TUNNEL_HOME"
    install -d -o "$TUNNEL_USER" -g "$TUNNEL_USER" -m 0700 "$TUNNEL_HOME/.ssh"
    if [ -f "$BACKUP_DIR/authorized_keys.before" ]; then
      install -o "$TUNNEL_USER" -g "$TUNNEL_USER" -m 0600 \
        "$BACKUP_DIR/authorized_keys.before" "$TUNNEL_HOME/.ssh/authorized_keys"
    fi
  fi
  if [ -f "$BACKUP_DIR/tmpfiles.before" ]; then
    cp -p "$BACKUP_DIR/tmpfiles.before" "$TMPFILES_CONF"
    if [ "${VRSPI_SKIP_SYSTEMCTL:-0}" != "1" ]; then
      systemd-tmpfiles --create "$TMPFILES_CONF" || true
    fi
  fi
  rm -rf "$TUNNEL_AUTH_DIR"
  reload_sshd
  echo "rolled back vrspi-tunnel SSH lockdown from $BACKUP_DIR"
  exit 0
fi

# Save a one-time pre-lockdown baseline so re-runs never clobber the original backup.
if [ ! -f "$BACKUP_DIR/sshd_config.before" ]; then
  install -d -m 0700 "$BACKUP_DIR"
  cp -p "$SSHD_CONFIG" "$BACKUP_DIR/sshd_config.before"
  [ -f "$TUNNEL_HOME/.ssh/authorized_keys" ] && \
    cp -p "$TUNNEL_HOME/.ssh/authorized_keys" "$BACKUP_DIR/authorized_keys.before"
  [ -f "$TMPFILES_CONF" ] && cp -p "$TMPFILES_CONF" "$BACKUP_DIR/tmpfiles.before"
fi

if ! id -u "$TUNNEL_USER" >/dev/null 2>&1; then
  useradd --system --no-create-home --home-dir "$TUNNEL_HOME" \
          --shell /usr/sbin/nologin "$TUNNEL_USER"
fi

install -d -o root -g "$TUNNEL_USER" -m 0750 "$TUNNEL_AUTH_DIR"
if [ ! -s "$TUNNEL_AUTH_KEYS" ] && [ -s "$TUNNEL_HOME/.ssh/authorized_keys" ]; then
  install -o root -g "$TUNNEL_USER" -m 0640 \
    "$TUNNEL_HOME/.ssh/authorized_keys" "$TUNNEL_AUTH_KEYS"
elif [ ! -e "$TUNNEL_AUTH_KEYS" ]; then
  install -o root -g "$TUNNEL_USER" -m 0640 /dev/null "$TUNNEL_AUTH_KEYS"
else
  chown "root:$TUNNEL_USER" "$TUNNEL_AUTH_KEYS"
  chmod 0640 "$TUNNEL_AUTH_KEYS"
fi

install -d -o root -g root -m 0755 "$TUNNEL_HOME"
rm -rf "$TUNNEL_HOME/.ssh" "$TUNNEL_HOME/.cache"
chown -R root:root "$TUNNEL_HOME"
chmod 0755 "$TUNNEL_HOME"

install -d -o root -g root -m 0755 "$RUN_ROOT"
install -d -o "$TUNNEL_USER" -g "$TUNNEL_USER" -m 0700 "$DEVICE_DIR"
mkdir -p "$(dirname "$TMPFILES_CONF")"
cat > "$TMPFILES_CONF" <<EOF
d $RUN_ROOT 0755 root root -
d $DEVICE_DIR 0700 $TUNNEL_USER $TUNNEL_USER -
EOF
if [ "${VRSPI_SKIP_SYSTEMCTL:-0}" != "1" ]; then
  systemd-tmpfiles --create "$TMPFILES_CONF"
fi
if [ "${VRSPI_RELAY_KEEP_LEGACY_SOCKETS:-0}" != "1" ]; then
  rm -f "$DEVICE_DIR"/*@*.sock
fi

python3 - "$SSHD_CONFIG" "$TUNNEL_USER" "$TUNNEL_AUTH_KEYS" "$SSHD_BIN" <<'PY'
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

sshd_config = Path(sys.argv[1])
tunnel_user = sys.argv[2]
auth_keys = sys.argv[3]
sshd_bin = sys.argv[4]

start_marker = "# --- vrspi relay device tunnels ---"
end_marker = "# --- end vrspi relay device tunnels ---"

desired_block = f"""{start_marker}
Match User {tunnel_user}
    # 'remote' permits -R and refuses -L for both TCP and Unix sockets, so
    # this account cannot reach internal ports or other users' device sockets.
    AllowTcpForwarding remote
    AllowStreamLocalForwarding remote
    AuthorizedKeysFile {auth_keys}
    PermitOpen none
    PermitTTY no
    X11Forwarding no
    AllowAgentForwarding no
    StreamLocalBindUnlink yes
{end_marker}
"""

original = sshd_config.read_text(encoding="utf-8")
lines = original.splitlines(keepends=True)
out = []
i = 0
replaced = False
while i < len(lines):
    stripped = lines[i].strip()
    if stripped == start_marker:
        replaced = True
        out.append(desired_block)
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

if not replaced:
    if out and not out[-1].endswith("\n"):
        out[-1] += "\n"
    if out and out[-1].strip() != "":
        out.append("\n")
    out.append(desired_block)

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

reload_sshd
echo "vrspi-tunnel SSH lockdown applied (rollback saved at $BACKUP_DIR)."
