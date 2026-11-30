#!/usr/bin/env bash
#
# Writes /opt/vrspi-relay/oauth2-proxy.env, fetching the client secret from
# Keycloak directly:
#   sudo bash write-oauth2-env.sh
#
# Neither the client secret nor the cookie secret is ever printed. Both exist
# only in a root-only file, so they do not end up in a terminal scrollback, a
# shell history, or an agent transcript.
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }

REALM=vrspi
CLIENT=vrspi-relay
TARGET=/opt/vrspi-relay/oauth2-proxy.env
KC=/opt/keycloak/bin/kcadm.sh

internal_id="$(docker exec vrspi-keycloak "$KC" get clients -r "$REALM" \
  -q "clientId=$CLIENT" --fields id --format csv --noquotes 2>/dev/null | tr -d '\r' | head -1)"

if [ -z "$internal_id" ]; then
  echo "could not find the '$CLIENT' client in realm '$REALM'." >&2
  echo "kcadm's login may have expired. Re-authenticate, then re-run this:" >&2
  echo >&2
  echo "  docker exec -it vrspi-keycloak $KC config credentials \\" >&2
  echo "    --server http://localhost:8080 --realm master --user vrspi-admin" >&2
  exit 1
fi

secret="$(docker exec vrspi-keycloak "$KC" get "clients/$internal_id/client-secret" \
  -r "$REALM" 2>/dev/null \
  | python3 -c 'import json,sys; print(json.load(sys.stdin).get("value",""))')"

if [ -z "$secret" ]; then
  echo "the client exists but has no secret; is it set to confidential?" >&2
  exit 1
fi

cookie="$(openssl rand -base64 32 | tr -- '+/' '-_')"

# Readable by the deploying user's group, because `env_file` is read by the
# compose CLI rather than the daemon: root-only would force every later
# `docker compose` through sudo. This concedes nothing, since deploying here
# already requires docker group membership, which can read any file on the
# host by mounting it into a container as root.
install -m 0640 -o root -g "${SUDO_USER:-root}" /dev/null "$TARGET"
cat > "$TARGET" <<ENV
OAUTH2_PROXY_CLIENT_ID=$CLIENT
OAUTH2_PROXY_CLIENT_SECRET=$secret
OAUTH2_PROXY_COOKIE_SECRET=$cookie
ENV

echo "wrote $TARGET"
ls -l "$TARGET"
echo "client id: $CLIENT (internal $internal_id)"
echo "secret and cookie secret written without being displayed."
