#!/bin/sh
# The nginx container only bind-mounts /usr/local/nginx/certs, so a renewed
# cert has to be copied there and nginx reloaded, or the site serves the old
# one until it expires.
set -e
[ "$RENEWED_LINEAGE" = "/etc/letsencrypt/live/app.vrspi.com" ] || exit 0
install -m 644 "$RENEWED_LINEAGE/fullchain.pem" /usr/local/nginx/certs/app-vrspi.crt
install -m 600 "$RENEWED_LINEAGE/privkey.pem"   /usr/local/nginx/certs/app-vrspi.key
docker exec nginx_reverse_proxy nginx -s reload
