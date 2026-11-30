#!/usr/bin/env bash
#
# Root work that does not depend on DNS. Run once:
#   sudo bash root-phase1.sh
#
# Host account and device directory, the sshd Match block, the pinned client
# binary, and the :80 server block so certbot has somewhere to answer. Safe to
# re-run.
set -euo pipefail
cd "$(dirname "$0")"
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }

echo "== 1/3 host preparation =="
bash ./install-host.sh

echo
echo "== 2/3 nginx :80 block =="
python3 ./insert-nginx-block.py ./nginx-app-vrspi-80.conf "vrspi-relay-80"
docker exec nginx_reverse_proxy nginx -s reload
echo "reloaded."

echo
echo "== 3/3 neighbours (shared nginx.conf) =="
bash ./check-neighbours.sh || {
  echo
  echo "a neighbour did not answer as expected. The backup is beside"
  echo "/usr/local/nginx/nginx.conf; restore it and reload if needed." >&2
  exit 1
}

echo
echo "phase 1 done. Still needed, in order:"
echo "  - DNS: app -> 194.163.130.197 (Namecheap)"
echo "  - the vrspi-relay Keycloak client + /opt/vrspi-relay/oauth2-proxy.env"
echo "  - docker compose up (no sudo needed; kheiro is in the docker group)"
echo "  - sudo bash root-phase2.sh   (certificate + the :443 block)"
