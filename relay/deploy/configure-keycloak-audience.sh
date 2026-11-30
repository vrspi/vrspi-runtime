#!/usr/bin/env bash
#
# Configures the `oidc-audience-mapper` (`aud=vrspi-relay`) on the Keycloak
# `vrspi-cli` client so CLI bearer requests to `/api/devices/register` and
# `DELETE /api/devices/<id>` satisfy oauth2-proxy's
# `--extra-jwt-issuers=https://auth.vrspi.com/realms/vrspi=vrspi-relay` ([R1]).
#
# Modes:
#   sudo bash ./configure-keycloak-audience.sh           # idempotent create/update
#   sudo bash ./configure-keycloak-audience.sh --status  # exit 0 if present, 1 if absent
#   sudo bash ./configure-keycloak-audience.sh --remove  # delete mapper (for rollback)
#
# Reads Keycloak master admin credentials from `/home/kheiro/deploy/vrspi-auth/.env`
# without printing secrets, and removes its temporary kcadm config on exit.
set -euo pipefail

[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

MODE="${1:---apply}"
case "$MODE" in
  --apply|--status|--remove) ;;
  *)
    echo "usage: configure-keycloak-audience.sh [--apply|--status|--remove]" >&2
    exit 2
    ;;
esac

AUTH_ENV="${VRSPI_KEYCLOAK_ENV:-/home/kheiro/deploy/vrspi-auth/.env}"
KC_CONTAINER="${VRSPI_KEYCLOAK_CONTAINER:-vrspi-keycloak}"
KC_BIN="${VRSPI_KCADM_BIN:-/opt/keycloak/bin/kcadm.sh}"
REALM="${VRSPI_KEYCLOAK_REALM:-vrspi}"
CLIENT_ID="${VRSPI_CLI_CLIENT_ID:-vrspi-cli}"
AUDIENCE="${VRSPI_RELAY_AUDIENCE:-vrspi-relay}"
MAPPER_NAME="${VRSPI_RELAY_MAPPER_NAME:-vrspi-relay-audience}"
CFG="/tmp/kcadm-relay-aud-$$.config"

[ -f "$AUTH_ENV" ] || { echo "missing Keycloak env file: $AUTH_ENV" >&2; exit 1; }

cleanup() {
  docker exec "$KC_CONTAINER" rm -f "$CFG" >/dev/null 2>&1 || true
}
trap cleanup EXIT HUP INT TERM

# Load ADMIN_USER / ADMIN_PASSWORD in a subshell-safe way without tracing.
set +x
# shellcheck disable=SC1090
. "$AUTH_ENV"
: "${ADMIN_USER:?ADMIN_USER missing in $AUTH_ENV}"
: "${ADMIN_PASSWORD:?ADMIN_PASSWORD missing in $AUTH_ENV}"

docker exec "$KC_CONTAINER" "$KC_BIN" config credentials \
  --config "$CFG" \
  --server http://localhost:8080 \
  --realm master \
  --user "$ADMIN_USER" \
  --password "$ADMIN_PASSWORD" >/dev/null 2>&1

INTERNAL_ID="$(
  docker exec "$KC_CONTAINER" "$KC_BIN" get clients -r "$REALM" \
    --config "$CFG" -q "clientId=$CLIENT_ID" --fields id --format csv --noquotes \
    | tr -d '\r' | head -n 1
)"
if [ -z "$INTERNAL_ID" ]; then
  echo "could not find client '$CLIENT_ID' in realm '$REALM'" >&2
  exit 1
fi

MAPPERS_JSON="$(
  docker exec "$KC_CONTAINER" "$KC_BIN" get \
    "clients/$INTERNAL_ID/protocol-mappers/models" -r "$REALM" --config "$CFG"
)"

EXISTING_INFO="$(
  python3 - "$MAPPERS_JSON" "$MAPPER_NAME" "$AUDIENCE" <<'PY'
import json
import sys

mappers = json.loads(sys.argv[1])
name = sys.argv[2]
audience = sys.argv[3]

for mapper in mappers:
    if mapper.get("name") == name or (
        mapper.get("protocolMapper") == "oidc-audience-mapper"
        and mapper.get("config", {}).get("included.client.audience") == audience
    ):
        cfg = mapper.get("config") or {}
        exact = (
            mapper.get("protocol") == "openid-connect"
            and mapper.get("protocolMapper") == "oidc-audience-mapper"
            and cfg.get("included.client.audience") == audience
            and cfg.get("access.token.claim") == "true"
            and cfg.get("id.token.claim") == "false"
        )
        print(f"{mapper['id']}\t{'exact' if exact else 'drift'}")
        sys.exit(0)

print("")
PY
)"

MAPPER_ID="$(printf '%s' "$EXISTING_INFO" | cut -f1)"
MAPPER_STATE="$(printf '%s' "$EXISTING_INFO" | cut -f2)"

if [ "$MODE" = "--status" ]; then
  if [ -n "$MAPPER_ID" ] && [ "$MAPPER_STATE" = "exact" ]; then
    echo "present ($MAPPER_ID)"
    exit 0
  fi
  echo "absent"
  exit 1
fi

if [ "$MODE" = "--remove" ]; then
  if [ -z "$MAPPER_ID" ]; then
    echo "keycloak mapper '$MAPPER_NAME' already absent on $CLIENT_ID"
    exit 0
  fi
  docker exec "$KC_CONTAINER" "$KC_BIN" delete \
    "clients/$INTERNAL_ID/protocol-mappers/models/$MAPPER_ID" \
    -r "$REALM" --config "$CFG" >/dev/null
  echo "removed keycloak mapper '$MAPPER_NAME' ($MAPPER_ID) from $CLIENT_ID"
  exit 0
fi

PAYLOAD="$(
  python3 - "$MAPPER_NAME" "$AUDIENCE" "$MAPPER_ID" <<'PY'
import json
import sys

name, audience, mapper_id = sys.argv[1], sys.argv[2], sys.argv[3]
doc = {
    "name": name,
    "protocol": "openid-connect",
    "protocolMapper": "oidc-audience-mapper",
    "consentRequired": False,
    "config": {
        "included.client.audience": audience,
        "id.token.claim": "false",
        "access.token.claim": "true",
        "introspection.token.claim": "true",
        "lightweight.claim": "false",
    },
}
if mapper_id:
    doc["id"] = mapper_id
print(json.dumps(doc))
PY
)"

if [ -n "$MAPPER_ID" ] && [ "$MAPPER_STATE" = "exact" ]; then
  echo "keycloak mapper '$MAPPER_NAME' (aud=$AUDIENCE) already configured on $CLIENT_ID"
  exit 0
fi

if [ -n "$MAPPER_ID" ]; then
  printf '%s\n' "$PAYLOAD" | docker exec -i "$KC_CONTAINER" "$KC_BIN" update \
    "clients/$INTERNAL_ID/protocol-mappers/models/$MAPPER_ID" \
    -r "$REALM" --config "$CFG" -f - >/dev/null
  echo "updated keycloak mapper '$MAPPER_NAME' ($MAPPER_ID, aud=$AUDIENCE) on $CLIENT_ID"
else
  printf '%s\n' "$PAYLOAD" | docker exec -i "$KC_CONTAINER" "$KC_BIN" create \
    "clients/$INTERNAL_ID/protocol-mappers/models" \
    -r "$REALM" --config "$CFG" -f - >/dev/null
  echo "created keycloak mapper '$MAPPER_NAME' (aud=$AUDIENCE) on $CLIENT_ID"
fi
