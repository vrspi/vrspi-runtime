#!/usr/bin/env bash
#
# Root work that depends on DNS and on the containers already running:
#   sudo bash root-phase2.sh
#
# Certificate, the renewal hook, then the :443 block. Checks its own
# preconditions first, because nginx refuses to load a config whose
# certificate is missing or whose upstream cannot be resolved -- and that
# refusal stops every site on this box, client sites included.
set -euo pipefail
cd "$(dirname "$0")"
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }

HOST=app.vrspi.com
EXPECTED_IP=194.163.130.197

echo "== preconditions =="
resolved="$(getent hosts "$HOST" | awk '{print $1}' | head -1 || true)"
if [ "$resolved" != "$EXPECTED_IP" ]; then
  echo "  $HOST resolves to '${resolved:-nothing}', expected $EXPECTED_IP" >&2
  echo "  add the A record at Namecheap and wait for it to propagate." >&2
  exit 1
fi
echo "  dns ok: $HOST -> $resolved"

for container in vrspi-relay vrspi-relay-auth; do
  state="$(docker inspect -f '{{.State.Status}}' "$container" 2>/dev/null | tr -d '\r\n')"
  [ -n "$state" ] || state=missing
  if [ "$state" != "running" ]; then
    echo "  $container is '$state'; nginx cannot resolve a stopped upstream" >&2
    exit 1
  fi
  echo "  $container ok: running"
done

echo
echo "== certificate =="
if [ ! -d "/etc/letsencrypt/live/$HOST" ]; then
  certbot certonly --webroot -w /usr/local/nginx/html \
    -d "$HOST" --non-interactive --agree-tos -m admin@vrspi.com \
    --cert-name "$HOST"
else
  echo "  already issued"
fi

install -m 0755 ./app-vrspi.sh "/etc/letsencrypt/renewal-hooks/deploy/app-vrspi.sh"
# Run the hook now: certbot writes to /etc/letsencrypt/live, which the nginx
# container cannot see, so until this runs there is no certificate where nginx
# looks for one.
RENEWED_LINEAGE="/etc/letsencrypt/live/$HOST" \
  /etc/letsencrypt/renewal-hooks/deploy/app-vrspi.sh || true
test -s /usr/local/nginx/certs/app-vrspi.crt
test -s /usr/local/nginx/certs/app-vrspi.key
echo "  certificate in place for nginx"

echo
echo "== nginx :443 block =="
python3 ./insert-nginx-block.py ./nginx-app-vrspi-443.conf "vrspi-relay-443"
docker exec nginx_reverse_proxy nginx -s reload
echo "reloaded."

echo
echo "== neighbours =="
bash ./check-neighbours.sh || { echo "a neighbour regressed; restore the backup" >&2; exit 1; }

echo
echo "== app.vrspi.com =="
code="$(curl -s -o /dev/null -m 20 -w '%{http_code}' "https://$HOST/")"
echo "  https://$HOST/ -> $code (302 to Keycloak is correct)"
echo
echo "phase 2 done. Then: certbot renew --dry-run"
