# Deploying Vrspi Relay v2 on 194.163.130.197

Concrete runbook for the shared-nginx Contabo box (`app.vrspi.com`). Spec and
security review: `../../.local/prd/vrspi-browser-connect.md` (Spec v2, `[R1]`–`[R7]`).

## Architecture (v2 — outbound WSS tunnel, no SSH)

- **Device → Relay**: each user's Vrspi server dials `wss://app.vrspi.com/api/devices/tunnel`
  over TLS 443 with `X-Vrspi-Device-Token` (`Sec-WebSocket-Protocol: vrspi-tunnel.1`).
  No OpenSSH, no `curl`, no open inbound port, and no shared `vrspi-tunnel` SSH account.
- **Edge (`nginx_reverse_proxy`)**: terminates TLS for `app.vrspi.com`, sets
  `X-Real-IP` and `X-Forwarded-For` from `$remote_addr` (`[R2]`), clears any
  visitor-supplied `X-Forwarded-{Preferred-Username,User,Email}`, and proxies
  WebSocket upgrades on `/api/devices/tunnel` and `/attach` to `vrspi-relay-auth`.
- **Auth proxy (`vrspi-relay-auth`, oauth2-proxy v7.7.1)**:
  - Authenticates browser sessions (`keycloak-oidc` with PKCE S256).
  - Authenticates CLI bearer calls (`--skip-jwt-bearer-tokens=true` +
    `--extra-jwt-issuers=https://auth.vrspi.com/realms/vrspi=vrspi-relay`).
  - Skips auth only on `--skip-auth-route=GET=^/api/devices/tunnel$`, where the
    relay authenticates `X-Vrspi-Device-Token` itself and ignores all identity headers.
- **Relay (`vrspi-relay`)**: runs as unprivileged `vrspi-relay` on `relay-internal`
  only, reads owner identity from `X-Forwarded-Email` (`[R1]`), serves self-hosted
  static UI from `/opt/vrspi-relay/static:ro`, keeps per-tunnel Unix sockets inside
  an isolated `0700` container `tmpfs` (`/run/vrspi-relay/tunnels`), and stores
  only `sha256(device_token)` in `/var/lib/vrspi-relay/devices.json`.

---

## Upgrading the Existing Box to Relay v2 (`task_12`)

Run **only** after `task_d` and `task_10` are verified and the operator approves:

```sh
# Copy relay/ (vrspi_relay.py, static/, deploy/) to the VPS, then inside deploy/:
sudo bash ./deploy-v2.sh
```

What `deploy-v2.sh` does, in order:
1. Verifies required files, TLS certs, `oauth2-proxy.env`, `nginx_reverse_proxy`, and `vrspi-keycloak`.
2. Saves a full pre-v2 snapshot under `/var/backups/vrspi-relay/v2-<timestamp>` (linked at `/var/backups/vrspi-relay/v2-latest`).
3. Configures the `vrspi-relay-audience` (`aud=vrspi-relay`) mapper on Keycloak client `vrspi-cli` (`configure-keycloak-audience.sh --apply`).
4. Stops old relay containers, runs `install-host.sh` (creates `vrspi-relay`, removes legacy `vrspi-tunnel` SSH `Match` block, tmpfiles, and `/run/vrspi`, stages `vrspi_relay.py` + `static/`, verifies the Linux `vrspi` client SHA-256), and starts `vrspi-relay-init`, `vrspi-relay`, and `vrspi-relay-auth`.
5. Replaces the `vrspi-relay-443` block in `/usr/local/nginx/nginx.conf` via `insert-nginx-block.py --replace` (`nginx -t` gated with automatic restore) and reloads nginx.
6. Verifies `https://app.vrspi.com/` (`302`), `/api/devices/tunnel` with `Origin` (`403`), `/api/devices/tunnel` plain `GET` (`400` from relay, confirming `--skip-auth-route`), and all shared neighbour sites (`check-neighbours.sh`).

### One-command rollback

```sh
sudo bash ./rollback-v2.sh
```

Restores the previous `/opt/vrspi-relay`, compose stack, `nginx.conf` (`nginx -t` + reload), legacy `vrspi-tunnel` SSH state (if present in the snapshot), and Keycloak mapper state, then re-checks every neighbour site.

---

## Interim v1 SSH Lockdown (`task_3`, before Relay v2 deploys)

If locking down the live v1 `vrspi-tunnel` SSH account ahead of the full v2 rollout:

```sh
sudo bash ./lockdown-ssh.sh
# Roll back if needed:
sudo bash ./lockdown-ssh.sh --rollback
```

---

## Fresh Box Order (if setting up from scratch)

1. DNS `A` record: `app.vrspi.com` → `194.163.130.197`.
2. `sudo bash ./root-phase1.sh` (`install-host.sh` + `:80` ACME vhost).
3. Create confidential client `vrspi-relay` in Keycloak realm `vrspi`, run `sudo bash ./write-oauth2-env.sh`, and run `sudo bash ./configure-keycloak-audience.sh --apply`.
4. `sudo cp ./docker-compose.yml /opt/vrspi-relay/ && (cd /opt/vrspi-relay && sudo docker compose --env-file relay.env up -d)`.
5. `sudo bash ./root-phase2.sh` (Let's Encrypt cert, renewal hook `app-vrspi.sh`, `:443` vhost, neighbour check).
