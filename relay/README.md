# Vrspi relay

Serves the browser terminal: sign in, see your devices, click one, work on it.

Verified end to end on 2026-10-23: a WebSocket attach produced 30 KB of ANSI
from a live session, and the decoded screen contained that session's own
`RUNTIME`, `WORKSPACES` and `AGENTS` chrome.

## How it works

Each enrolled device holds an outbound `ssh -N -R` that publishes its client
socket as `/run/vrspi/devices/<owner>@<device>.sock`. The relay lists those
sockets, and on attach runs an **ordinary `vrspi` client** inside a PTY with
its client-socket override pointed at the chosen one, bridging the PTY to the
WebSocket.

That is the whole design: the browser talks to the same client a local user
runs, so there is no second implementation of the client protocol to keep in
step, and every session, pane and agent behaves identically whether it is
reached locally or remotely.

Ownership is encoded in the socket filename, so the relay decides who may
attach without a database it would also have to secure. Enrollment creates
those names; a signed-in user cannot invent one.

## What it does not do

The relay terminates the SSH forward, so **it can read session bytes**. A
compromised relay is a compromised session. Closing that needs a
browser-to-device handshake carried *through* the relay; until then this is
trusted infrastructure and should be treated as such when deciding who
administers the box.

It also performs no authentication of its own. It trusts a header naming the
signed-in user, and refuses to start unless told which header that is.

## Deploying

### 1. A restricted account for device tunnels

```sh
useradd --create-home --shell /usr/sbin/nologin vrspi-tunnel
install -d -o vrspi-tunnel -g vrspi-tunnel -m 0755 /run/vrspi/devices
```

Each enrolled device gets one line in
`/home/vrspi-tunnel/.ssh/authorized_keys`, and the restrictions are what keep a
stolen device key from being a shell on your server:

```
restrict,port-forwarding,command="/bin/false" <device public key> owner@device
```

`restrict` denies everything, including port forwarding, so the one capability
this key exists for is handed back by name. `restrict` on its own produces a
key that refuses its own tunnel. Only *remote* forwarding is wanted, and that
is not expressible per key, which is what the `Match` block below is for.

In `sshd_config`:

```
Match User vrspi-tunnel
    AllowTcpForwarding remote
    StreamLocalBindUnlink yes
    PermitOpen none
    X11Forwarding no
    AllowAgentForwarding no
    PermitTTY no
```

`AllowTcpForwarding remote` permits the reverse forward and nothing else, so
the account cannot be used to reach other hosts from your VPS.

### 2. The relay

```sh
VRSPI_RELAY_DEVICE_DIR=/run/vrspi/devices \
VRSPI_RELAY_BIN=/usr/local/bin/vrspi \
VRSPI_RELAY_USER_HEADER=X-Forwarded-Preferred-Username \
VRSPI_RELAY_HOST=127.0.0.1 VRSPI_RELAY_PORT=8787 \
python3 vrspi_relay.py
```

Standard library only, so there is nothing to install beyond Python 3.11+ and
the `vrspi` binary. Run it as a user that can read the device directory and
nothing else of interest.

Loopback only. It must never be exposed directly, because it trusts a header
anyone could set.

### 3. The proxy that actually authenticates

oauth2-proxy in front, against the existing Keycloak realm at
`auth.vrspi.com`, setting the username header the relay was told to trust.
nginx then proxies `/` to oauth2-proxy, which proxies to the relay, and must
pass WebSocket upgrades through:

```nginx
location /app/ {
    proxy_pass http://127.0.0.1:4180/;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_read_timeout 1d;
    proxy_buffering off;
}
```

`proxy_buffering off` matters: with buffering on, a terminal feels broken
because output arrives in batches rather than as it is produced.

## Local development

```sh
VRSPI_RELAY_DEVICE_DIR=/tmp/vrspi-dev/devices \
VRSPI_RELAY_DEV_USER=you VRSPI_RELAY_PORT=8787 python3 vrspi_relay.py
```

`VRSPI_RELAY_DEV_USER` replaces the proxy and is refused on any non-loopback
bind. To stand in for a device without a relay, splice a socket in the device
directory to your own client socket; `ssh -R` produces exactly that.
