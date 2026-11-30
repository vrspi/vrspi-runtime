#!/usr/bin/env python3
"""Vrspi relay: browser terminals on a user's own machine, over a tunnel the
machine opens itself.

Each device's Vrspi server keeps one outbound WebSocket to this relay
(`/api/devices/tunnel`, authenticated with a revocable device token). For every
live tunnel the relay listens on a private Unix socket; each connection to it
becomes one stream inside the tunnel, which the device ends at its own local
client socket. When a signed-in user opens a device in the browser, the relay
runs an ordinary `vrspi client` in a PTY against that socket and bridges the
PTY to the browser's WebSocket. So the browser talks to the same client every
local user runs, there is no second implementation of the client protocol, and
nothing on the user's machine calls ssh, curl or any other program.

Standard library only, on purpose: this runs on the operator's own VPS and the
smaller its dependency surface, the less there is to patch on a box that can
reach into people's laptops.

Browser and API authentication is delegated. The relay trusts a header naming
the signed-in user, which an authenticating proxy in front of it sets
(oauth2-proxy against Keycloak, in this deployment). It refuses to serve at
all unless told who that proxy is, because a relay that answers
unauthenticated requests hands out terminal sessions on other people's
machines. The tunnel route is the exception: the proxy skips it, so the relay
ignores every identity header there and takes the owner from the device token
alone.

Because that proxy authenticates with a cookie, the browser routes also have
to prove the request comes from our own page: /attach requires an Origin from
VRSPI_RELAY_ORIGINS, and every response carries a strict CSP. The page itself
(relay/static/) loads only self-hosted scripts pinned by SRI.

Wire protocol and limits: .local/prd/vrspi-browser-connect.md, "Spec v2".
"""

from __future__ import annotations

import base64
import collections
import fcntl
import hashlib
import hmac
import json
import os
import pty
import queue
import re
import secrets
import signal
import socket
import struct
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

VRSPI_BIN = os.environ.get("VRSPI_RELAY_BIN", "vrspi")
LISTEN_HOST = os.environ.get("VRSPI_RELAY_HOST", "127.0.0.1")
LISTEN_PORT = int(os.environ.get("VRSPI_RELAY_PORT", "8787"))
# Header the authenticating proxy sets (X-Forwarded-Email in production: [R1],
# oauth2-proxy leaves the preferred-username header empty for bearer
# requests). Empty means "unauthenticated", which is refused at startup rather
# than at request time: a relay that boots and then serves sessions to anyone
# is worse than one that does not boot.
USER_HEADER = os.environ.get("VRSPI_RELAY_USER_HEADER", "")
# Only needed for local development, where there is no proxy in front.
DEV_USER = os.environ.get("VRSPI_RELAY_DEV_USER", "")

REGISTRY_PATH = Path(
    os.environ.get("VRSPI_RELAY_REGISTRY", "/var/lib/vrspi-relay/devices.json")
)
# One private socket per live tunnel. Owned by the relay uid, mode 0700: no
# sshd and no other account ever binds in here.
TUNNEL_DIR = Path(os.environ.get("VRSPI_RELAY_TUNNEL_DIR", "/run/vrspi-relay/tunnels"))
TUNNEL_URL = os.environ.get("VRSPI_RELAY_TUNNEL_URL", "wss://app.vrspi.com/api/devices/tunnel")
MIN_DEVICE_VERSION = os.environ.get("VRSPI_RELAY_MIN_DEVICE_VERSION", "0.9.8")
MAX_DEVICES_PER_OWNER = int(os.environ.get("VRSPI_RELAY_MAX_DEVICES", "10"))
MAX_BODY = 8 * 1024
# Registration hands out device tokens, which only reach the owner's own
# tunnel. It can still be closed while a deploy is in progress.
REGISTRATION_OPEN = os.environ.get("VRSPI_RELAY_REGISTRATION", "open").strip().lower() != "closed"

# The only pages allowed to drive this relay from a browser. A browser always
# sends Origin on a WebSocket handshake, so /attach refuses any handshake
# without one of these: that is what stops another site's page from opening a
# terminal with the user's cookie (cross-site WebSocket hijacking).
ALLOWED_ORIGINS: frozenset[str] = frozenset(
    part.strip().rstrip("/").lower()
    for part in os.environ.get("VRSPI_RELAY_ORIGINS", "https://app.vrspi.com").split(",")
    if part.strip()
)

# The browser UI. Kept out of this file so it can be served with a strict CSP
# (no inline script) and so xterm is self-hosted and pinned by hash rather than
# fetched from a CDN at page load.
STATIC_DIR = Path(
    os.environ.get("VRSPI_RELAY_STATIC_DIR", str(Path(__file__).resolve().parent / "static"))
)
STATIC_TYPES = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".woff2": "font/woff2",
    ".txt": "text/plain; charset=utf-8",
}
STATIC_SEGMENT = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")

# Largest WebSocket frame a browser may send. Keystrokes, pastes and resize
# messages fit easily; without a cap a client could announce a frame of 2^63
# bytes and the relay would try to buffer it.
MAX_WS_FRAME = int(os.environ.get("VRSPI_RELAY_MAX_WS_FRAME", str(256 * 1024)))
MAX_COLS, MAX_ROWS = 500, 200

# -- tunnel protocol (spec v2 sections 3 to 5) --------------------------------
SUBPROTOCOL = "vrspi-tunnel.1"
MSG_OPEN, MSG_OPEN_OK, MSG_OPEN_FAIL, MSG_DATA, MSG_WINDOW, MSG_CLOSE = 1, 2, 3, 4, 5, 6
CLOSE_NORMAL, CLOSE_LOCAL_CLOSED, CLOSE_PROTOCOL, CLOSE_FLOW = 0, 1, 2, 3
WS_NORMAL, WS_GOING_AWAY = 1000, 1001
WS_PROTOCOL, WS_REVOKED, WS_REPLACED, WS_TOO_LARGE = 4400, 4401, 4409, 4413
MAX_DATA = 65536
MAX_MESSAGE = 5 + MAX_DATA
# What the relay puts in one DATA message: small enough that the whole
# message fits a 64 KiB WebSocket frame, whatever the device's frame limit.
RELAY_DATA_CHUNK = 65536 - 5
INITIAL_CREDIT = 256 * 1024
MAX_STREAMS = 8
OPEN_DEADLINE = 5.0
HANDSHAKE_TIMEOUT = 15.0
IDLE_TIMEOUT = 75.0
MAX_TUNNELS = int(os.environ.get("VRSPI_RELAY_MAX_TUNNELS", "256"))
# Failed tunnel logins: 10 a minute from one address, then 5 minutes of 429.
FAILURE_WINDOW, FAILURE_LIMIT, FAILURE_BLOCK, FAILURE_TABLE = 60.0, 10, 300.0, 4096

# -- metering (Pro contract P3, .local/prd/vrspi-pro.md) ------------------------
# Per owner and UTC month: counts only, never terminal content ([R7]).
# Empty means "next to the registry", resolved when used.
USAGE_DIR = os.environ.get("VRSPI_RELAY_USAGE_DIR", "")
USAGE_FLUSH_SECONDS = 60.0
USAGE_KEEP_MONTHS = 13
# The console reads usage on a second listener that nginx and oauth2-proxy
# never route to. Unset port: no admin listener at all.
ADMIN_HOST = os.environ.get("VRSPI_RELAY_ADMIN_HOST", "") or LISTEN_HOST
ADMIN_PORT = int(os.environ.get("VRSPI_RELAY_ADMIN_PORT", "0") or "0")
ADMIN_TOKEN = os.environ.get("VRSPI_RELAY_ADMIN_TOKEN", "")
ADMIN_TOKEN_MIN = 32

DEVICE_ID = re.compile(r"^[0-9a-f]{32}$")
INSTALL_ID = re.compile(r"^[0-9a-f]{32}$")
DEVICE_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
DEVICE_TOKEN = re.compile(r"^vdt_[A-Za-z0-9_-]{43}$")
VERSION = re.compile(r"^(\d+)\.(\d+)\.(\d+)")
LOOPBACK = {"127.0.0.1", "::1"}

# One writer at a time inside this process, and a file lock in case a second
# relay process (a restart overlapping the old one) shares the volume.
_REGISTRY_LOCK = threading.Lock()


def log(message: str) -> None:
    """[R7] Callers pass ids, owners, codes and byte counts only: never DATA
    payloads, never tokens."""
    sys.stderr.write(f"relay: {message}\n")


class RelayError(Exception):
    """A request the relay refuses, carrying the status and the sentence the
    caller sees."""

    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.message = message


# -- registry ----------------------------------------------------------------


def _now() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def load_registry() -> dict[str, dict]:
    """The registry, or an empty one if it was never written.

    An unreadable registry is an error, never an empty one: treating it as
    empty would make the next write erase every device on the relay.
    """
    try:
        raw = REGISTRY_PATH.read_text(encoding="utf-8")
    except FileNotFoundError:
        return {}
    except OSError as error:
        raise RelayError(500, f"The device registry cannot be read: {error}.") from None
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        raise RelayError(500, "The device registry is corrupt.") from None
    if not isinstance(data, dict) or not all(
        isinstance(key, str)
        and DEVICE_ID.match(key)
        and isinstance(entry, dict)
        and isinstance(entry.get("owner"), str)
        for key, entry in data.items()
    ):
        raise RelayError(500, "The device registry is corrupt.")
    return data


def atomic_write(path: Path, data: bytes, mode: int) -> None:
    """Temp file in the same directory, fsync, rename. A reader sees the old
    file or the new one, never half of either."""
    handle, temp_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    try:
        with os.fdopen(handle, "wb") as temp:
            temp.write(data)
            temp.flush()
            os.fsync(temp.fileno())
        os.chmod(temp_name, mode)
        os.replace(temp_name, path)
    except BaseException:
        try:
            os.unlink(temp_name)
        except OSError:
            pass
        raise
    try:
        directory = os.open(path.parent, os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    except OSError:
        pass


def save_registry(registry: dict[str, dict]) -> None:
    REGISTRY_PATH.parent.mkdir(parents=True, exist_ok=True)
    body = json.dumps(registry, indent=2, sort_keys=True).encode() + b"\n"
    atomic_write(REGISTRY_PATH, body, 0o600)


class _FileLock:
    def __enter__(self) -> "_FileLock":
        _REGISTRY_LOCK.acquire()
        try:
            REGISTRY_PATH.parent.mkdir(parents=True, exist_ok=True)
            self.handle = open(REGISTRY_PATH.with_name(REGISTRY_PATH.name + ".lock"), "a")
            fcntl.flock(self.handle, fcntl.LOCK_EX)
        except BaseException:
            _REGISTRY_LOCK.release()
            raise
        return self

    def __exit__(self, *exc) -> None:
        try:
            fcntl.flock(self.handle, fcntl.LOCK_UN)
            self.handle.close()
        finally:
            _REGISTRY_LOCK.release()


def new_device_token() -> str:
    return "vdt_" + base64.urlsafe_b64encode(secrets.token_bytes(32)).decode().rstrip("=")


def token_hash(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


def register_device(owner: str, request: object) -> dict:
    """Records (owner, install_id) and issues a fresh device token.

    [R4] Idempotent per (owner, install_id): the same machine signing in to
    the same account keeps its device_id and gets a new token, which retires
    the old one. The same install_id under another account is a different
    device; answering 409 there would both break switching accounts and tell
    one user another user's install_id exists.
    """
    if not isinstance(request, dict):
        raise RelayError(400, "Send a JSON object with name and install_id.")
    name = request.get("name")
    if not isinstance(name, str) or not DEVICE_NAME.match(name):
        raise RelayError(
            400,
            "name must be 1-64 letters, digits, dots, dashes or underscores, "
            "starting with a letter or digit.",
        )
    install_id = request.get("install_id")
    if not isinstance(install_id, str) or not INSTALL_ID.match(install_id):
        raise RelayError(400, "install_id must be 32 lowercase hex characters.")
    # `public_key` from 0.9.6 and 0.9.7 clients is accepted and ignored.
    token = new_device_token()
    with _FileLock():
        registry = load_registry()
        device_id = next(
            (
                key
                for key, entry in registry.items()
                if entry["owner"] == owner and entry.get("install_id") == install_id
            ),
            None,
        )
        now = _now()
        rotated = device_id is not None
        if device_id is None:
            owned = sum(1 for entry in registry.values() if entry["owner"] == owner)
            if owned >= MAX_DEVICES_PER_OWNER:
                raise RelayError(
                    409,
                    f"This account already has {owned} devices, the most allowed. "
                    "Remove one at app.vrspi.com first.",
                )
            device_id = secrets.token_hex(16)
            registry[device_id] = {"owner": owner, "install_id": install_id, "created_at": now}
        entry = registry[device_id]
        entry.pop("public_key", None)
        entry.update(name=name, token_hash=token_hash(token), updated_at=now)
        save_registry(registry)
    if rotated:
        # The live tunnel logged in with the token just retired.
        close_tunnel(device_id, WS_REVOKED, "token rotated")
        end_browser_sessions(device_id, "device token rotated")
    METER.devices_changed(owner)
    log(f"registered {device_id} for {owner}" + (" (token rotated)" if rotated else ""))
    return {"device_id": device_id, "device_token": token, "tunnel_url": TUNNEL_URL}


def remove_device(owner: str, device_id: str) -> None:
    if not DEVICE_ID.match(device_id):
        raise RelayError(404, "No such device.")
    with _FileLock():
        registry = load_registry()
        entry = registry.get(device_id)
        # Someone else's device and a missing one look the same, so the
        # answer does not confirm that an id exists.
        if entry is None or entry["owner"] != owner:
            raise RelayError(404, "No such device.")
        del registry[device_id]
        save_registry(registry)
    close_tunnel(device_id, WS_REVOKED, "device removed")
    end_browser_sessions(device_id, "device removed")
    log(f"removed {device_id} for {owner}")


def device_for_token(token: str) -> tuple[str, dict] | None:
    """[R4] Format first, then compare hashes in constant time. Every entry is
    compared, so the time taken does not depend on where a match is."""
    if not DEVICE_TOKEN.match(token):
        return None
    wanted = token_hash(token)
    found = None
    for device_id, entry in load_registry().items():
        stored = entry.get("token_hash")
        if isinstance(stored, str) and hmac.compare_digest(stored, wanted) and found is None:
            found = (device_id, entry)
    return found


def list_devices(user: str) -> list[dict]:
    """Devices this user may attach to. Ownership comes only from the
    registry, which only their signed-in owner can write; `connected` means
    the device has a live tunnel right now."""
    devices = []
    for device_id, entry in sorted(
        load_registry().items(), key=lambda item: (item[1].get("name", ""), item[0])
    ):
        if entry["owner"] != user:
            continue
        devices.append(
            {
                "id": device_id,
                "name": entry.get("name") or device_id[:8],
                "connected": live_tunnel(device_id) is not None,
                "removable": True,
            }
        )
    return devices


def device_socket(user: str, device_id: str) -> Path | None:
    """The tunnel socket of a device this user owns, if it is online."""
    if not DEVICE_ID.match(device_id):
        return None
    entry = load_registry().get(device_id)
    if entry is None or entry["owner"] != user:
        return None
    tunnel = live_tunnel(device_id)
    return tunnel.socket_path if tunnel is not None else None


# -- metering (P3) ----------------------------------------------------------------

MONTH = re.compile(r"^(\d{4})-(0[1-9]|1[0-2])$")
USAGE_FILE = re.compile(r"^(\d{4})-(0[1-9]|1[0-2])\.json$")
USAGE_COUNTERS = ("session_seconds", "active_seconds", "sessions", "bytes_in", "bytes_out")


def usage_dir() -> Path:
    return Path(USAGE_DIR) if USAGE_DIR else REGISTRY_PATH.parent / "usage"


def utc_month(at: float | None = None) -> str:
    return time.strftime("%Y-%m", time.gmtime(time.time() if at is None else at))


def month_index(month: str) -> int:
    year, number = month.split("-")
    return int(year) * 12 + int(number) - 1


def owned_device_count(owner: str) -> int:
    try:
        return sum(1 for entry in load_registry().values() if entry["owner"] == owner)
    except RelayError:
        return 0


class MeteredSession:
    """One open /attach. The browser thread counts bytes in, the PTY thread
    bytes out, and the flusher drains both: hence the lock. Only lengths are
    seen here, never the bytes themselves."""

    def __init__(self, owner: str, opened: float) -> None:
        self.owner = owner
        self.opened = opened  # time.monotonic()
        self.lock = threading.Lock()
        self.credited_seconds = 0
        self.credited_active = 0
        self.bytes_in = 0
        self.bytes_out = 0
        # Wall-clock minutes in which any byte moved, and the last minute
        # already credited, so a minute is never counted twice.
        self.minutes: set[int] = set()
        self.last_minute = -1

    def moved(self, direction: str, count: int) -> None:
        if count <= 0:
            return
        with self.lock:
            setattr(self, direction, getattr(self, direction) + count)
            self.minutes.add(int(time.time() // 60))

    def drain(self, now: float) -> dict[str, int]:
        """What happened since the last drain. Seconds are whole and exact:
        the total so far minus what was already credited. Active seconds are
        whole minutes with traffic, and never more than the session's own
        seconds."""
        with self.lock:
            total = max(0, int(now - self.opened))
            seconds = total - self.credited_seconds
            self.credited_seconds = total
            fresh = [minute for minute in self.minutes if minute > self.last_minute]
            if fresh:
                self.last_minute = max(fresh)
            self.minutes.clear()
            active = min(60 * len(fresh), total - self.credited_active)
            self.credited_active += active
            delta = {
                "session_seconds": seconds,
                "active_seconds": active,
                "bytes_in": self.bytes_in,
                "bytes_out": self.bytes_out,
            }
            self.bytes_in = self.bytes_out = 0
        return delta


class Meter:
    """Usage per owner and UTC month, in usage/YYYY-MM.json.

    Deltas collect in memory and are merged into the month's file at least
    every USAGE_FLUSH_SECONDS, so a crash loses at most that much. Each flush
    credits to the month it happens in, so a session across midnight on the
    1st is split between the two months. Files older than USAGE_KEEP_MONTHS
    are deleted.
    """

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.open: set[MeteredSession] = set()
        self.pending: dict[tuple[str, str], dict[str, int]] = {}

    def _add(self, month: str, owner: str, delta: dict[str, int]) -> None:
        row = self.pending.setdefault((month, owner), {})
        for name, value in delta.items():
            if name == "max_devices":
                row[name] = max(row.get(name, 0), value)
            elif value:
                row[name] = row.get(name, 0) + value
        row["last_seen"] = int(time.time())

    def start(self, owner: str) -> MeteredSession:
        session = MeteredSession(owner, time.monotonic())
        devices = owned_device_count(owner)
        with self.lock:
            self.open.add(session)
            self._add(utc_month(), owner, {"sessions": 1, "max_devices": devices})
        return session

    def end(self, session: MeteredSession) -> None:
        with self.lock:
            self.open.discard(session)
            self._add(utc_month(), session.owner, session.drain(time.monotonic()))
        self.flush()

    def devices_changed(self, owner: str) -> None:
        devices = owned_device_count(owner)
        with self.lock:
            self._add(utc_month(), owner, {"max_devices": devices})

    def tick(self) -> None:
        """Credit every open session up to now, then write."""
        now = time.monotonic()
        month = utc_month()
        with self.lock:
            for session in list(self.open):
                self._add(month, session.owner, session.drain(now))
        self.flush()

    def flush(self) -> None:
        with self.lock:
            pending, self.pending = self.pending, {}
        if not pending:
            return
        by_month: dict[str, dict[str, dict[str, int]]] = {}
        for (month, owner), row in pending.items():
            by_month.setdefault(month, {})[owner] = row
        failed: dict[tuple[str, str], dict[str, int]] = {}
        for month, rows in by_month.items():
            try:
                self._merge(month, rows)
            except OSError as error:
                log(f"usage {month}: cannot write, will retry: {error}")
                failed.update({(month, owner): row for owner, row in rows.items()})
        if failed:
            # Back into pending, on top of anything counted meanwhile.
            with self.lock:
                for (month, owner), row in failed.items():
                    row.pop("last_seen", None)
                    self._add(month, owner, row)
        self.prune()

    def _merge(self, month: str, rows: dict[str, dict[str, int]]) -> None:
        directory = usage_dir()
        directory.mkdir(parents=True, exist_ok=True, mode=0o700)
        path = directory / f"{month}.json"
        descriptor = os.open(directory / ".lock", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(descriptor, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            data = read_usage_file(path, quarantine=True)
            for owner, row in rows.items():
                current = data.setdefault(owner, {})
                for name in USAGE_COUNTERS:
                    current[name] = int(current.get(name, 0)) + row.get(name, 0)
                current["max_devices"] = max(
                    int(current.get("max_devices", 0)), row.get("max_devices", 0)
                )
                current["last_seen"] = max(int(current.get("last_seen", 0)), row["last_seen"])
            body = json.dumps(data, indent=1, sort_keys=True).encode() + b"\n"
            atomic_write(path, body, 0o600)

    def prune(self, now: float | None = None) -> None:
        oldest = month_index(utc_month(now)) - (USAGE_KEEP_MONTHS - 1)
        try:
            names = os.listdir(usage_dir())
        except OSError:
            return
        for name in names:
            match = USAGE_FILE.match(name)
            if match and month_index(f"{match.group(1)}-{match.group(2)}") < oldest:
                try:
                    (usage_dir() / name).unlink()
                    log(f"usage {name}: older than {USAGE_KEEP_MONTHS} months, deleted")
                except OSError:
                    pass

    def run(self, stop: threading.Event) -> None:
        while not stop.wait(USAGE_FLUSH_SECONDS):
            try:
                self.tick()
            except Exception as error:  # the flusher must outlive any one bad write
                log(f"usage flush failed: {error}")


def read_usage_file(path: Path, quarantine: bool = False) -> dict[str, dict]:
    """A month's usage. A corrupt file is moved aside, not overwritten, so
    whatever it held can still be recovered by hand."""
    try:
        data = json.loads(path.read_text())
    except FileNotFoundError:
        return {}
    except (json.JSONDecodeError, UnicodeDecodeError):
        data = None
    if isinstance(data, dict) and all(isinstance(row, dict) for row in data.values()):
        return data
    if quarantine:
        aside = path.with_name(f"{path.name}.corrupt-{int(time.time())}")
        os.replace(path, aside)
        log(f"usage {path.name}: corrupt, moved to {aside.name}")
    return {}


METER = Meter()


# -- tunnel login rate limit --------------------------------------------------


class FailureLimiter:
    """[R2] Failed tunnel logins per source address, in a bounded table.

    The oldest address is evicted past FAILURE_TABLE entries, so a client
    spraying addresses can neither grow memory nor, since each address only
    blocks itself, lock anyone else out.
    """

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.table: collections.OrderedDict[str, list] = collections.OrderedDict()

    def blocked(self, address: str, now: float | None = None) -> bool:
        now = time.monotonic() if now is None else now
        with self.lock:
            record = self.table.get(address)
            return record is not None and record[1] > now

    def fail(self, address: str, now: float | None = None) -> None:
        now = time.monotonic() if now is None else now
        with self.lock:
            failures, blocked_until = self.table.pop(address, ([], 0.0))
            failures = [moment for moment in failures if now - moment < FAILURE_WINDOW]
            failures.append(now)
            if len(failures) >= FAILURE_LIMIT:
                blocked_until, failures = now + FAILURE_BLOCK, []
            self.table[address] = [failures, blocked_until]
            while len(self.table) > FAILURE_TABLE:
                self.table.popitem(last=False)


LOGIN_FAILURES = FailureLimiter()


# -- live tunnels -------------------------------------------------------------

_LIVE_LOCK = threading.Lock()
LIVE_TUNNELS: dict[str, "Tunnel"] = {}


class TunnelProtocolError(Exception):
    pass


# Open browser sessions per device. Revoking a device ends them at once; a
# tunnel that merely dropped does not, because the `vrspi client` behind each
# session reconnects to the same socket path when the device comes back.
_BROWSER_LOCK = threading.Lock()
BROWSER_SESSIONS: dict[str, set] = {}


def end_browser_sessions(device_id: str, reason: str) -> None:
    with _BROWSER_LOCK:
        enders = BROWSER_SESSIONS.pop(device_id, set())
    for end in list(enders):
        end(WS_REVOKED, reason)


def live_tunnel(device_id: str) -> "Tunnel | None":
    with _LIVE_LOCK:
        return LIVE_TUNNELS.get(device_id)


def close_tunnel(device_id: str, code: int, reason: str) -> None:
    tunnel = live_tunnel(device_id)
    if tunnel is not None:
        tunnel.close(code, reason)


class Stream:
    """One browser session inside a tunnel: a connection accepted on the
    tunnel's socket (from the `vrspi client` a Bridge runs), carried to the
    device as stream `id`."""

    def __init__(self, stream_id: int, conn: socket.socket) -> None:
        self.id = stream_id
        self.conn = conn
        self.opened = threading.Event()
        self.failed = False
        self.closed = False
        self.cond = threading.Condition()
        # Bytes the relay may still send to the device, and bytes the device
        # may still send to the relay (spec v2 section 4, flow control).
        self.send_credit = INITIAL_CREDIT
        self.recv_credit = INITIAL_CREDIT
        self.outbox: queue.Queue[bytes | None] = queue.Queue()
        self.bytes_to_device = 0
        self.bytes_from_device = 0


class Tunnel:
    """One device's outbound WebSocket and the streams inside it."""

    def __init__(self, conn: socket.socket, device_id: str, owner: str) -> None:
        self.conn = conn
        self.device_id = device_id
        self.owner = owner
        self.socket_path = TUNNEL_DIR / f"{device_id}.sock"
        self.listener: socket.socket | None = None
        self.send_lock = threading.Lock()
        self.streams: dict[int, Stream] = {}
        self.streams_lock = threading.Lock()
        self.next_stream_id = 1
        self.closed = threading.Event()
        self.torn_down = False
        self.close_code: int | None = None
        self.started = time.monotonic()

    # -- lifecycle --

    def bind(self) -> None:
        """Listens on the device's socket path. Called under _LIVE_LOCK by the
        handshake, before the tunnel is published. An earlier tunnel for the
        same device may still hold the path; unlinking it only detaches the
        name, and that tunnel's teardown will not unlink ours."""
        TUNNEL_DIR.mkdir(parents=True, exist_ok=True)
        try:
            self.socket_path.unlink()
        except FileNotFoundError:
            pass
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            listener.bind(str(self.socket_path))
            os.chmod(self.socket_path, 0o600)
            listener.listen(MAX_STREAMS)
        except OSError:
            listener.close()
            raise
        self.listener = listener

    def run(self) -> None:
        """Reads the device's messages until the tunnel ends. Runs on the
        handler thread that accepted the upgrade."""
        threading.Thread(target=self.accept_loop, daemon=True).start()
        self.conn.settimeout(IDLE_TIMEOUT)
        message: bytearray | None = None
        try:
            while not self.closed.is_set():
                try:
                    frame = ws_read_frame(self.conn, MAX_MESSAGE)
                except WsProtocolError as error:
                    self.close(WS_TOO_LARGE if error.code == 1009 else WS_PROTOCOL, error.reason)
                    return
                except socket.timeout:
                    self.close(WS_GOING_AWAY, "idle")
                    return
                except OSError:
                    return
                if frame is None:
                    return
                fin, opcode, payload = frame
                if opcode == 0x8:
                    self.close(WS_NORMAL, "device closed")
                    return
                if opcode == 0x9:
                    self.send_frame(payload, 0xA)
                    continue
                if opcode == 0xA:
                    continue
                if opcode == 0x1:
                    self.close(WS_PROTOCOL, "text frame")
                    return
                if opcode == 0x2:
                    if message is not None:
                        self.close(WS_PROTOCOL, "interleaved message")
                        return
                    message = bytearray(payload)
                else:  # continuation
                    if message is None:
                        self.close(WS_PROTOCOL, "stray continuation")
                        return
                    message += payload
                if len(message) > MAX_MESSAGE:
                    self.close(WS_TOO_LARGE, "message too large")
                    return
                if not fin:
                    continue
                complete, message = bytes(message), None
                try:
                    self.handle_message(complete)
                except TunnelProtocolError as error:
                    self.close(WS_PROTOCOL, str(error))
                    return
        finally:
            self.close(WS_NORMAL, "")

    def close(self, code: int, reason: str) -> None:
        if self.closed.is_set():
            return
        self.closed.set()
        self.close_code = code
        try:
            with self.send_lock:
                self.conn.sendall(ws_close_frame(code, reason))
        except OSError:
            pass
        try:
            self.conn.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.teardown(reason)

    def teardown(self, reason: str) -> None:
        with _LIVE_LOCK:
            if self.torn_down:
                return
            self.torn_down = True
            # [R5] Only the tunnel that is still the live one may remove the
            # table entry and the socket path: one displaced by 4409 must
            # never unlink its successor's socket.
            if LIVE_TUNNELS.get(self.device_id) is self:
                del LIVE_TUNNELS[self.device_id]
                try:
                    self.socket_path.unlink()
                except OSError:
                    pass
        if self.listener is not None:
            try:
                self.listener.close()
            except OSError:
                pass
        with self.streams_lock:
            streams = list(self.streams.values())
        for stream in streams:
            self.drop_stream(stream, None)
        try:
            self.conn.close()
        except OSError:
            pass
        log(
            f"tunnel {self.device_id} for {self.owner} closed "
            f"({self.close_code} {reason or 'ended'}) after {int(time.monotonic() - self.started)}s"
        )

    # -- sending --

    def send_frame(self, payload: bytes, opcode: int = 0x2) -> bool:
        if self.closed.is_set():
            return False
        try:
            with self.send_lock:
                self.conn.sendall(ws_frame(payload, opcode))
            return True
        except OSError:
            self.close(WS_GOING_AWAY, "send failed")
            return False

    def send_message(self, kind: int, stream_id: int, payload: bytes = b"") -> bool:
        return self.send_frame(struct.pack(">BI", kind, stream_id) + payload)

    # -- streams --

    def accept_loop(self) -> None:
        listener = self.listener
        while listener is not None and not self.closed.is_set():
            try:
                conn, _ = listener.accept()
            except OSError:
                return
            with self.streams_lock:
                if self.closed.is_set() or len(self.streams) >= MAX_STREAMS or self.next_stream_id > 0xFFFFFFFF:
                    conn.close()
                    continue
                # Non-zero, increasing, never reused within this tunnel.
                stream = Stream(self.next_stream_id, conn)
                self.next_stream_id += 1
                self.streams[stream.id] = stream
            threading.Thread(target=self.run_stream, args=(stream,), daemon=True).start()

    def run_stream(self, stream: Stream) -> None:
        if not self.send_message(MSG_OPEN, stream.id):
            self.drop_stream(stream, None)
            return
        # [R5] The device has 5 s to answer OPEN.
        if not stream.opened.wait(OPEN_DEADLINE):
            log(f"tunnel {self.device_id}: stream {stream.id} not opened in time")
            self.drop_stream(stream, CLOSE_NORMAL)
            return
        if stream.failed:
            return
        threading.Thread(target=self.write_loop, args=(stream,), daemon=True).start()
        while True:
            with stream.cond:
                while stream.send_credit <= 0 and not stream.closed:
                    stream.cond.wait(1.0)
                if stream.closed:
                    return
                budget = min(RELAY_DATA_CHUNK, stream.send_credit)
            try:
                chunk = stream.conn.recv(budget)
            except OSError:
                chunk = b""
            if not chunk:
                self.drop_stream(stream, CLOSE_LOCAL_CLOSED)
                return
            with stream.cond:
                if stream.closed:
                    return
                stream.send_credit -= len(chunk)
            stream.bytes_to_device += len(chunk)
            if not self.send_message(MSG_DATA, stream.id, chunk):
                return

    def write_loop(self, stream: Stream) -> None:
        """Device → local socket. Credit goes back only after the bytes are
        written onward, so a slow reader slows the device down instead of
        filling the relay's memory."""
        while True:
            item = stream.outbox.get()
            if item is None:
                return
            try:
                stream.conn.sendall(item)
            except OSError:
                self.drop_stream(stream, CLOSE_LOCAL_CLOSED)
                return
            with stream.cond:
                if stream.closed:
                    return
                stream.recv_credit += len(item)
            self.send_message(MSG_WINDOW, stream.id, struct.pack(">I", len(item)))

    def drop_stream(self, stream: Stream, reason: int | None) -> None:
        """Ends a stream once; tells the device why when `reason` is given."""
        with self.streams_lock:
            if self.streams.get(stream.id) is not stream:
                return
            del self.streams[stream.id]
        with stream.cond:
            stream.closed = True
            stream.cond.notify_all()
        stream.opened.set()
        stream.outbox.put(None)
        try:
            stream.conn.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            stream.conn.close()
        except OSError:
            pass
        if reason is not None:
            self.send_message(MSG_CLOSE, stream.id, bytes([reason]))
        log(
            f"tunnel {self.device_id}: stream {stream.id} closed, "
            f"{stream.bytes_to_device} bytes out, {stream.bytes_from_device} in"
        )

    def handle_message(self, message: bytes) -> None:
        if len(message) < 5:
            raise TunnelProtocolError("short message")
        kind, stream_id = struct.unpack(">BI", message[:5])
        payload = message[5:]
        if kind not in (MSG_OPEN_OK, MSG_OPEN_FAIL, MSG_DATA, MSG_WINDOW, MSG_CLOSE):
            raise TunnelProtocolError(f"message type {kind}")
        with self.streams_lock:
            stream = self.streams.get(stream_id)
        if stream is None:
            # Unknown or already closed: answer for that id, keep the tunnel.
            if kind in (MSG_DATA, MSG_WINDOW):
                self.send_message(MSG_CLOSE, stream_id, bytes([CLOSE_PROTOCOL]))
            return
        if kind == MSG_OPEN_OK:
            if stream.opened.is_set():
                self.drop_stream(stream, CLOSE_PROTOCOL)
            else:
                stream.opened.set()
        elif kind == MSG_OPEN_FAIL:
            stream.failed = True
            stream.opened.set()
            self.drop_stream(stream, None)
        elif kind == MSG_CLOSE:
            self.drop_stream(stream, None)
        elif kind == MSG_DATA:
            if not stream.opened.is_set() or not 1 <= len(payload) <= MAX_DATA:
                self.drop_stream(stream, CLOSE_PROTOCOL)
                return
            with stream.cond:
                if len(payload) > stream.recv_credit:
                    violation = True
                else:
                    violation = False
                    stream.recv_credit -= len(payload)
            if violation:
                self.drop_stream(stream, CLOSE_FLOW)
                return
            stream.bytes_from_device += len(payload)
            stream.outbox.put(payload)
        elif kind == MSG_WINDOW:
            if len(payload) != 4:
                self.drop_stream(stream, CLOSE_PROTOCOL)
                return
            (increment,) = struct.unpack(">I", payload)
            with stream.cond:
                # [R5] A zero increment, or credit past the window, is a
                # flow-control violation.
                violation = increment == 0 or stream.send_credit + increment > INITIAL_CREDIT
                if not violation:
                    stream.send_credit += increment
                    stream.cond.notify_all()
            if violation:
                self.drop_stream(stream, CLOSE_FLOW)


class Bridge:
    """A `vrspi` client in a PTY, wired to one WebSocket."""

    def __init__(self, socket_path: Path, cols: int, rows: int) -> None:
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            env = dict(os.environ)
            # Anything identifying a pane or a server must go before the client
            # starts. Inherited, they make the client believe it was launched
            # inside a Vrspi pane, which it refuses as a nested session; and an
            # inherited API socket path wins over the client override below, so
            # the browser would silently attach to whatever server happens to
            # run beside the relay instead of the chosen device.
            for name in (
                "VRSPI_ENV",
                "HERDR_ENV",
                "VRSPI_PANE_ID",
                "HERDR_PANE_ID",
                "VRSPI_TAB_ID",
                "HERDR_TAB_ID",
                "VRSPI_WORKSPACE_ID",
                "HERDR_WORKSPACE_ID",
                "VRSPI_SOCKET_PATH",
                "HERDR_SOCKET_PATH",
                "VRSPI_BIN_PATH",
                "HERDR_BIN_PATH",
            ):
                env.pop(name, None)
            # The override is the whole trick: an unmodified client, pointed at
            # the chosen device's tunnel socket.
            env["VRSPI_CLIENT_SOCKET_PATH"] = str(socket_path)
            env["HERDR_CLIENT_SOCKET_PATH"] = str(socket_path)
            env["TERM"] = env.get("TERM", "xterm-256color")
            env["COLUMNS"] = str(cols)
            env["LINES"] = str(rows)
            # `client`, never a bare launch, for two reasons that both break
            # the browser terminal on a clean server. A bare launch requires a
            # signed-in account on the machine it runs on, which a relay
            # container does not have and could not complete anyway because
            # the sign-in opens a browser. And a bare launch auto-detects: with
            # no server to attach to it would start a fresh empty session
            # inside the relay, so the operator would reach a blank terminal
            # instead of their device and have no way to tell the difference.
            # The browser user is already authenticated at the relay edge, and
            # the device's own server remains the authority for the session.
            os.execvpe(VRSPI_BIN, [VRSPI_BIN, "client"], env)
        self.resize(cols, rows)

    def resize(self, cols: int, rows: int) -> None:
        import termios

        size = struct.pack("HHHH", rows, cols, 0, 0)
        try:
            fcntl.ioctl(self.fd, termios.TIOCSWINSZ, size)
        except OSError:
            pass

    def close(self) -> None:
        try:
            os.close(self.fd)
        except OSError:
            pass
        try:
            os.kill(self.pid, signal.SIGHUP)
            os.waitpid(self.pid, 0)
        except (OSError, ChildProcessError):
            pass


# -- WebSocket framing ----------------------------------------------------------


def ws_frame(payload: bytes, opcode: int = 0x2) -> bytes:
    header = bytearray([0x80 | opcode])
    length = len(payload)
    if length < 126:
        header.append(length)
    elif length < 1 << 16:
        header.append(126)
        header += struct.pack(">H", length)
    else:
        header.append(127)
        header += struct.pack(">Q", length)
    return bytes(header) + payload


class WsProtocolError(Exception):
    """A frame the relay will not accept; `code` is the WebSocket close code."""

    def __init__(self, code: int, reason: str) -> None:
        super().__init__(reason)
        self.code = code
        self.reason = reason


DATA_OPCODES = {0x0, 0x1, 0x2}  # continuation, text, binary
CONTROL_OPCODES = {0x8, 0x9, 0xA}  # close, ping, pong


def unmask(payload: bytes, mask: bytes) -> bytes:
    if not payload:
        return payload
    repeated = (mask * (len(payload) // 4 + 1))[: len(payload)]
    return (int.from_bytes(payload, "big") ^ int.from_bytes(repeated, "big")).to_bytes(
        len(payload), "big"
    )


def ws_read_frame(conn: socket.socket, limit: int | None = None) -> tuple[bool, int, bytes] | None:
    """Reads one client frame as (fin, opcode, payload). None when the peer
    closes.

    Raises WsProtocolError for what RFC 6455 says a server must refuse: an
    unmasked client frame, an unknown opcode, an oversized control frame. A
    frame longer than `limit` is refused from its header alone, before any of
    its payload is read, so a client cannot make the relay buffer it.
    """
    limit = MAX_WS_FRAME if limit is None else limit

    def recv_exactly(count: int) -> bytes | None:
        chunks = bytearray()
        while len(chunks) < count:
            chunk = conn.recv(min(count - len(chunks), 65536))
            if not chunk:
                return None
            chunks += chunk
        return bytes(chunks)

    head = recv_exactly(2)
    if head is None:
        return None
    fin = bool(head[0] & 0x80)
    opcode = head[0] & 0x0F
    masked = head[1] & 0x80
    length = head[1] & 0x7F
    if head[0] & 0x70:
        raise WsProtocolError(1002, "reserved bits set")
    if opcode not in DATA_OPCODES | CONTROL_OPCODES:
        raise WsProtocolError(1002, "unknown opcode")
    if not masked:
        raise WsProtocolError(1002, "client frames must be masked")
    if opcode in CONTROL_OPCODES and (length > 125 or not fin):
        raise WsProtocolError(1002, "bad control frame")
    if length == 126:
        extended = recv_exactly(2)
        if extended is None:
            return None
        length = struct.unpack(">H", extended)[0]
    elif length == 127:
        extended = recv_exactly(8)
        if extended is None:
            return None
        length = struct.unpack(">Q", extended)[0]
    if length > limit:
        raise WsProtocolError(1009, "frame too large")
    mask = recv_exactly(4)
    if mask is None:
        return None
    payload = recv_exactly(length) if length else b""
    if payload is None:
        return None
    return fin, opcode, unmask(payload, mask)


def ws_read(conn: socket.socket, limit: int | None = None) -> tuple[int, bytes] | None:
    """Reads one client frame as (opcode, payload); see ws_read_frame."""
    frame = ws_read_frame(conn, limit)
    return None if frame is None else (frame[1], frame[2])


def ws_close_frame(code: int, reason: str = "") -> bytes:
    return ws_frame(struct.pack(">H", code) + reason.encode()[:120], 0x8)


def ws_accept(key: str) -> str:
    return base64.b64encode(hashlib.sha1((key + WS_GUID).encode()).digest()).decode()


# -- static UI ------------------------------------------------------------------


def static_file(relative: str) -> Path | None:
    """A file under STATIC_DIR, or None.

    Every path segment must be a plain name (no `..`, no hidden files, no
    encoded separators), the extension must be one the relay knows how to
    label, and the resolved file must still sit inside STATIC_DIR, so a
    symlink cannot lead out of it either.
    """
    segments = relative.split("/")
    if not segments or not all(STATIC_SEGMENT.match(part) and ".." not in part for part in segments):
        return None
    candidate = STATIC_DIR.joinpath(*segments)
    if candidate.suffix.lower() not in STATIC_TYPES:
        return None
    try:
        resolved = candidate.resolve(strict=True)
        root = STATIC_DIR.resolve(strict=True)
    except OSError:
        return None
    if root not in resolved.parents or not resolved.is_file():
        return None
    return resolved


def content_security_policy() -> str:
    """CSP for every relay response.

    Scripts come only from this origin (xterm is self-hosted and pinned by
    SRI in index.html). Styles allow 'unsafe-inline' because xterm 5 writes
    its theme into a <style> element at runtime; that permits styles only,
    never script. The WebSocket goes back to this same origin.
    """
    sockets = " ".join(
        sorted(
            origin.replace("https://", "wss://", 1).replace("http://", "ws://", 1)
            for origin in ALLOWED_ORIGINS
        )
    )
    return (
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; "
        f"img-src 'self' data:; font-src 'self'; connect-src 'self' {sockets}".rstrip()
        + "; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )


def version_tuple(value: str) -> tuple[int, int, int] | None:
    match = VERSION.match(value.strip())
    return tuple(int(part) for part in match.groups()) if match else None  # type: ignore[return-value]


# -- HTTP -----------------------------------------------------------------------


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "vrspi-relay"
    # [R5] Applied to the socket by StreamRequestHandler.setup: nothing may
    # hold a connection longer than this before its upgrade completes.
    timeout = HANDSHAKE_TIMEOUT

    def log_message(self, fmt: str, *args) -> None:
        sys.stderr.write("relay %s - %s\n" % (self.address_string(), fmt % args))

    def end_headers(self) -> None:
        # On every response, errors and the WebSocket upgrades included.
        self.send_header("Content-Security-Policy", content_security_policy())
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Cross-Origin-Resource-Policy", "same-origin")
        super().end_headers()

    def user(self) -> str | None:
        if USER_HEADER:
            value = self.headers.get(USER_HEADER, "").strip().lower()
            return value or None
        return DEV_USER.strip().lower() or None

    def send_json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def fail(self, error: Exception) -> None:
        # The body may be unread; closing keeps it from being parsed as the
        # next request on a kept-alive connection.
        self.close_connection = True
        if isinstance(error, RelayError):
            self.send_json(error.status, {"error": error.message})
            return
        log(f"storage error: {error}")
        self.send_json(500, {"error": "The relay could not save the change. Try again later."})

    def cross_site(self) -> bool:
        """True when the browser itself says another site made this request.

        Sec-Fetch-Site is set by the browser and cannot be forged by a page,
        so it backs up the Origin check on browsers that send it.
        """
        return self.headers.get("Sec-Fetch-Site", "").strip().lower() == "cross-site"

    def origin_allowed(self) -> bool:
        origin = self.headers.get("Origin")
        return origin is not None and origin.strip().rstrip("/").lower() in ALLOWED_ORIGINS

    def api_origin_ok(self) -> bool:
        """For the JSON API (register, remove).

        The device CLI calls these with a bearer token and no Origin, which no
        other site can do, so a missing Origin is accepted here. Any Origin
        that is present must be one of ours: browsers always send it on a
        cross-site POST or DELETE.
        """
        if self.cross_site():
            return False
        if self.headers.get("Origin") is None:
            return True
        return self.origin_allowed()

    def browser_origin_ok(self) -> bool:
        """For /attach, which only the app.vrspi.com page ever opens.

        Strict: the Origin must be present and be one of ours. Browsers
        always send Origin on a WebSocket handshake, so a missing one is not a
        browser on our page, and nothing else has a reason to attach.
        """
        return not self.cross_site() and self.origin_allowed()

    def direct_loopback(self) -> bool:
        """Reached straight from this machine, not through nginx (which always
        sets X-Real-IP). Only local tests and development look like this."""
        return self.client_address[0] in LOOPBACK and self.headers.get("X-Real-IP") is None

    def source_address(self) -> str:
        """[R2] The client's address as nginx saw it. The TCP peer is always
        oauth2-proxy's container, so using it would make every client share
        one rate-limit bucket."""
        real = self.headers.get("X-Real-IP", "").strip()
        if real:
            return real[:64]
        if self.client_address[0] in LOOPBACK:
            return self.client_address[0]
        return "unknown"

    def read_json(self) -> object:
        content_type = self.headers.get("Content-Type", "").split(";", 1)[0].strip()
        # A cross-site HTML form cannot send this type without a preflight the
        # relay never answers, so requiring it is a second CSRF guard.
        if content_type.lower() != "application/json":
            raise RelayError(415, "Send the request as application/json.")
        try:
            length = int(self.headers.get("Content-Length", ""))
        except ValueError:
            raise RelayError(411, "The request needs a Content-Length.") from None
        if length < 0 or length > MAX_BODY:
            self.close_connection = True
            raise RelayError(413, f"The request body is limited to {MAX_BODY} bytes.")
        raw = self.rfile.read(length)
        try:
            return json.loads(raw)
        except (json.JSONDecodeError, UnicodeDecodeError):
            raise RelayError(400, "The request body is not valid JSON.") from None

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        user = self.user()
        path = self.path.partition("?")[0].rstrip("/")
        try:
            if user is None:
                raise RelayError(401, "Not signed in.")
            if not self.api_origin_ok():
                raise RelayError(403, "Cross-site request refused.")
            if path != "/api/devices/register":
                raise RelayError(404, "Not found.")
            if not REGISTRATION_OPEN:
                raise RelayError(503, "Device registration is not open on this relay yet.")
            result = register_device(user, self.read_json())
        except (RelayError, OSError) as error:
            self.fail(error)
            return
        self.send_json(200, result)

    def do_DELETE(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        user = self.user()
        path = self.path.partition("?")[0].rstrip("/")
        prefix = "/api/devices/"
        try:
            if user is None:
                raise RelayError(401, "Not signed in.")
            if not self.api_origin_ok():
                raise RelayError(403, "Cross-site request refused.")
            if not path.startswith(prefix):
                raise RelayError(404, "Not found.")
            device_id = path[len(prefix):]
            remove_device(user, device_id)
        except (RelayError, OSError) as error:
            self.fail(error)
            return
        self.send_json(200, {"removed": device_id})

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        path, _, query = self.path.partition("?")
        path = path.rstrip("/") or "/"
        # Before any identity check: the proxy skips this route, so identity
        # headers here are whatever the client chose to send.
        if path == "/api/devices/tunnel":
            self.tunnel()
            return
        # The admin API lives only on the admin listener. Not even a 401
        # here, so this port does not hint that it exists.
        if path == "/internal" or path.startswith("/internal/"):
            self.send_error(404, "not found")
            return
        user = self.user()
        if user is None:
            # No identity means the proxy did not authenticate this request.
            self.send_error(401, "not signed in")
            return
        if path == "/":
            self.send_static("index.html")
            return
        if path.startswith("/static/"):
            self.send_static(path[len("/static/"):])
            return
        if path == "/api/devices":
            try:
                devices = list_devices(user)
            except RelayError as error:
                self.send_json(error.status, {"error": error.message})
                return
            self.send_json(200, {"user": user, "devices": devices})
            return
        if path == "/attach":
            self.attach(user, query)
            return
        self.send_error(404, "not found")

    def send_static(self, relative: str) -> None:
        target = static_file(relative)
        if target is None:
            self.send_error(404, "not found")
            return
        try:
            body = target.read_bytes()
        except OSError:
            self.send_error(404, "not found")
            return
        self.send_response(200)
        self.send_header("Content-Type", STATIC_TYPES[target.suffix.lower()])
        self.send_header("Content-Length", str(len(body)))
        # Revalidate every time: the page and its scripts change together, and
        # a stale app.js against a new relay is a confusing failure.
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        self.wfile.write(body)

    def refuse(self, status: int, message: str) -> None:
        self.close_connection = True
        self.send_json(status, {"error": message})

    def tunnel(self) -> None:
        """The device's own connection (spec v2 section 3)."""
        # A browser always sends Origin; the device never does.
        if self.headers.get("Origin") is not None:
            self.refuse(403, "Browsers cannot open a device tunnel.")
            return
        key = self.headers.get("Sec-WebSocket-Key")
        if not key or self.headers.get("Upgrade", "").lower() != "websocket":
            self.refuse(400, "Expected a WebSocket upgrade.")
            return
        address = self.source_address()
        if LOGIN_FAILURES.blocked(address):
            self.refuse(429, "Too many failed attempts. Try again in a few minutes.")
            return
        offered = {
            part.strip() for part in self.headers.get("Sec-WebSocket-Protocol", "").split(",")
        }
        if SUBPROTOCOL not in offered:
            self.refuse(400, f"Expected subprotocol {SUBPROTOCOL}.")
            return
        version = version_tuple(self.headers.get("X-Vrspi-Version", ""))
        minimum = version_tuple(MIN_DEVICE_VERSION) or (0, 0, 0)
        if version is None or version < minimum:
            self.refuse(426, "update Vrspi")
            return
        # [R1] The token header; Authorization only on direct loopback, since
        # in production oauth2-proxy would take a bearer for its own.
        token = self.headers.get("X-Vrspi-Device-Token", "").strip()
        if not token and self.direct_loopback():
            scheme, _, value = self.headers.get("Authorization", "").partition(" ")
            if scheme.lower() == "bearer":
                token = value.strip()
        try:
            found = device_for_token(token) if token else None
        except RelayError as error:
            self.refuse(error.status, error.message)
            return
        if found is None:
            LOGIN_FAILURES.fail(address)
            self.refuse(401, "Unknown or revoked device token.")
            return
        device_id, entry = found
        owner = entry["owner"]
        tunnel = Tunnel(self.connection, device_id, owner)
        with _LIVE_LOCK:
            previous = LIVE_TUNNELS.get(device_id)
            if previous is None and len(LIVE_TUNNELS) >= MAX_TUNNELS:
                full = True
            else:
                full = False
                try:
                    tunnel.bind()
                except OSError as error:
                    log(f"tunnel {device_id}: cannot listen: {error}")
                    full = None
                else:
                    LIVE_TUNNELS[device_id] = tunnel
        if full is True:
            self.refuse(503, "The relay is at capacity. Try again later.")
            return
        if full is None:
            self.refuse(500, "The relay could not open the tunnel.")
            return
        try:
            self.send_response(101, "Switching Protocols")
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", ws_accept(key))
            self.send_header("Sec-WebSocket-Protocol", SUBPROTOCOL)
            self.end_headers()
            self.wfile.flush()
        except OSError:
            tunnel.close(WS_GOING_AWAY, "handshake failed")
            if previous is not None:
                previous.close(WS_REPLACED, "replaced by a newer tunnel")
            return
        self.close_connection = True
        if previous is not None:
            # The newest wins: a laptop that changed networks should not wait
            # for its dead connection to time out.
            previous.close(WS_REPLACED, "replaced by a newer tunnel")
        log(f"tunnel {device_id} for {owner} open")
        tunnel.run()

    def attach(self, user: str, query: str) -> None:
        params = dict(
            part.split("=", 1) if "=" in part else (part, "")
            for part in query.split("&")
            if part
        )
        from urllib.parse import unquote

        if not self.browser_origin_ok():
            self.send_error(403, "cross-site request refused")
            return
        device_id = unquote(params.get("device", ""))
        try:
            target = device_socket(user, device_id)
        except RelayError:
            target = None
        if target is None:
            self.send_error(404, "no such device")
            return
        key = self.headers.get("Sec-WebSocket-Key")
        if not key or self.headers.get("Upgrade", "").lower() != "websocket":
            self.send_error(400, "expected a websocket upgrade")
            return
        self.send_response(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", ws_accept(key))
        self.end_headers()
        self.wfile.flush()

        def clamp(name: str, default: int, limit: int) -> int:
            try:
                return max(1, min(limit, int(params.get(name, default))))
            except ValueError:
                return default

        cols = clamp("cols", 100, MAX_COLS)
        rows = clamp("rows", 30, MAX_ROWS)
        bridge = Bridge(target, cols, rows)
        # P3: from the open handshake to close. Lengths only, never content.
        metered = METER.start(user)
        conn = self.connection
        # A browser terminal may sit idle for hours; the handshake timeout no
        # longer applies once it is open.
        conn.settimeout(None)
        stop = threading.Event()
        send_lock = threading.Lock()

        def send(frame: bytes) -> None:
            with send_lock:
                conn.sendall(frame)

        def end_session(code: int, reason: str) -> None:
            """Called when the device is revoked: close the browser's socket
            so the loop below ends and the client is stopped."""
            stop.set()
            try:
                send(ws_close_frame(code, reason))
            except OSError:
                pass
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

        with _BROWSER_LOCK:
            BROWSER_SESSIONS.setdefault(device_id, set()).add(end_session)

        def pump_pty() -> None:
            import select

            while not stop.is_set():
                try:
                    readable, _, _ = select.select([bridge.fd], [], [], 0.2)
                    if not readable:
                        continue
                    chunk = os.read(bridge.fd, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                try:
                    send(ws_frame(chunk))
                except OSError:
                    break
                metered.moved("bytes_out", len(chunk))
            if not stop.is_set():
                # The machine side ended (server stopped, laptop asleep, tunnel
                # dropped). The loop below is blocked in ws_read with no
                # timeout, so close the browser's socket too, or the tab keeps
                # showing a dead terminal as connected.
                end_session(1000, "device closed")

        reader = threading.Thread(target=pump_pty, daemon=True)
        reader.start()
        try:
            while not stop.is_set():
                try:
                    frame = ws_read(conn)
                except WsProtocolError as error:
                    log(f"closing {user}'s session: {error.reason}")
                    try:
                        send(ws_close_frame(error.code, error.reason))
                    except OSError:
                        pass
                    break
                if frame is None:
                    break
                opcode, payload = frame
                if opcode == 0x8:
                    break
                if opcode == 0x9:
                    send(ws_frame(payload, 0xA))
                    continue
                if opcode == 0xA:
                    continue
                if payload.startswith(b"\x00resize:"):
                    try:
                        new_cols, new_rows = payload[8:].decode().split(",", 1)
                        bridge.resize(
                            max(1, min(MAX_COLS, int(new_cols))),
                            max(1, min(MAX_ROWS, int(new_rows))),
                        )
                    except (ValueError, UnicodeDecodeError):
                        pass
                    continue
                os.write(bridge.fd, payload)
                metered.moved("bytes_in", len(payload))
        except OSError:
            pass
        finally:
            stop.set()
            with _BROWSER_LOCK:
                sessions = BROWSER_SESSIONS.get(device_id)
                if sessions is not None:
                    sessions.discard(end_session)
                    if not sessions:
                        del BROWSER_SESSIONS[device_id]
            bridge.close()
            METER.end(metered)
            self.close_connection = True


# -- admin listener (P3) -----------------------------------------------------------

ADMIN_FAILURES = FailureLimiter()


class AdminHandler(BaseHTTPRequestHandler):
    """The console's read access to usage, on its own port.

    Nginx and oauth2-proxy never route here: the port sits on a docker network
    shared only with the console, and the public listener answers 404 for
    /internal/*. A bearer token only the console holds is still required.
    """

    protocol_version = "HTTP/1.1"
    server_version = "vrspi-relay-admin"
    timeout = HANDSHAKE_TIMEOUT

    def log_message(self, fmt: str, *args) -> None:
        sys.stderr.write("relay-admin %s - %s\n" % (self.address_string(), fmt % args))

    def send_json(self, status: int, payload: dict, extra: dict[str, str] | None = None) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for name, value in (extra or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def authorized(self) -> bool:
        scheme, _, value = self.headers.get("Authorization", "").partition(" ")
        return (
            len(ADMIN_TOKEN) >= ADMIN_TOKEN_MIN
            and scheme.lower() == "bearer"
            and hmac.compare_digest(value.strip().encode(), ADMIN_TOKEN.encode())
        )

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        from urllib.parse import parse_qs

        address = self.client_address[0]
        if ADMIN_FAILURES.blocked(address):
            self.close_connection = True
            self.send_json(429, {"error": "Too many failed attempts."})
            return
        # Authentication before routing: without the token, every path looks
        # the same.
        if not self.authorized():
            ADMIN_FAILURES.fail(address)
            self.close_connection = True
            self.send_json(401, {"error": "Admin token required."}, {"WWW-Authenticate": "Bearer"})
            return
        path, _, query = self.path.partition("?")
        if path.rstrip("/") != "/internal/usage":
            self.send_json(404, {"error": "Not found."})
            return
        current = utc_month()
        month = parse_qs(query).get("month", [current])[0]
        if not MONTH.match(month):
            self.send_json(400, {"error": "month must be YYYY-MM."})
            return
        if month == current:
            # Open sessions count up to this moment.
            METER.tick()
        owners = read_usage_file(usage_dir() / f"{month}.json")
        self.send_json(200, {"month": month, "generated_at": int(time.time()), "owners": owners})


def prepare_tunnel_dir() -> None:
    """0700, owned by the relay, and empty: a restart dropped every tunnel, so
    any socket left here is stale."""
    TUNNEL_DIR.mkdir(parents=True, exist_ok=True)
    os.chmod(TUNNEL_DIR, 0o700)
    for leftover in TUNNEL_DIR.glob("*.sock"):
        try:
            leftover.unlink()
        except OSError:
            pass


def main() -> int:
    if not USER_HEADER and not DEV_USER:
        sys.stderr.write(
            "refusing to start: set VRSPI_RELAY_USER_HEADER to the header your\n"
            "authenticating proxy sets, or VRSPI_RELAY_DEV_USER for local testing.\n"
            "Serving sessions without knowing who is asking would hand out\n"
            "terminals on other people's machines.\n"
        )
        return 2
    if LISTEN_HOST not in {"127.0.0.1", "::1", "localhost"} and not USER_HEADER:
        sys.stderr.write("refusing to start: VRSPI_RELAY_DEV_USER is for loopback only.\n")
        return 2
    if static_file("index.html") is None:
        sys.stderr.write(
            f"refusing to start: the browser UI is missing ({STATIC_DIR / 'index.html'}).\n"
            "Mount relay/static next to vrspi_relay.py, or set VRSPI_RELAY_STATIC_DIR.\n"
        )
        return 2
    if not ALLOWED_ORIGINS:
        sys.stderr.write("refusing to start: VRSPI_RELAY_ORIGINS is empty, so no page could attach.\n")
        return 2
    if ADMIN_PORT:
        if len(ADMIN_TOKEN) < ADMIN_TOKEN_MIN:
            sys.stderr.write(
                f"refusing to start: VRSPI_RELAY_ADMIN_PORT is set, so VRSPI_RELAY_ADMIN_TOKEN\n"
                f"must be at least {ADMIN_TOKEN_MIN} characters.\n"
            )
            return 2
        if ADMIN_PORT == LISTEN_PORT:
            sys.stderr.write("refusing to start: the admin port must differ from VRSPI_RELAY_PORT.\n")
            return 2
    try:
        load_registry()
        prepare_tunnel_dir()
    except (RelayError, OSError) as error:
        sys.stderr.write(f"refusing to start: {getattr(error, 'message', error)}\n")
        return 2
    server = ThreadingHTTPServer((LISTEN_HOST, LISTEN_PORT), Handler)
    server.daemon_threads = True
    if ADMIN_PORT:
        admin = ThreadingHTTPServer((ADMIN_HOST, ADMIN_PORT), AdminHandler)
        admin.daemon_threads = True
        threading.Thread(target=admin.serve_forever, name="admin", daemon=True).start()
        log(f"admin listening on {ADMIN_HOST}:{ADMIN_PORT}")
    stop_meter = threading.Event()
    threading.Thread(target=METER.run, args=(stop_meter,), name="meter", daemon=True).start()

    def terminate(signum, frame) -> None:
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, terminate)
    log(f"listening on {LISTEN_HOST}:{LISTEN_PORT}, tunnels in {TUNNEL_DIR}, usage in {usage_dir()}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        # docker stop sends SIGTERM: write what the last minute counted.
        stop_meter.set()
        METER.tick()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
