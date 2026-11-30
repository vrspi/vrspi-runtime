"""Relay metering (Pro contract P3, .local/prd/vrspi-pro.md).

Usage per owner and UTC month in usage/YYYY-MM.json: session seconds, active
seconds, sessions, bytes each way, most devices registered, last seen. Counts
only: no terminal content is ever written ([R7]). The console reads it on a
separate admin listener behind a bearer token; the public listener never
serves /internal/*.
"""

import base64
import http.client
import json
import os
import pathlib
import socket
import struct
import sys
import threading
import time
import unittest
from http.server import ThreadingHTTPServer

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from relay_test_support import OURS, OWNER, OTHER, USER_HEADER, RelayCase

ADMIN_TOKEN = "a" * 24 + "-console-admin-token-0123"
SECRET = "VRSPI_SECRET_KEYSTROKES_42"


class EchoBridge:
    """Stands in for `vrspi client` in a PTY: echoes what the browser types."""

    instances = []

    def __init__(self, target, cols, rows):
        self.fd_socket, self.far = socket.socketpair()
        self.fd = self.fd_socket.fileno()
        self.resized = []
        EchoBridge.instances.append(self)
        threading.Thread(target=self._echo, daemon=True).start()

    def _echo(self):
        while True:
            try:
                chunk = self.far.recv(65536)
            except OSError:
                return
            if not chunk:
                return
            try:
                self.far.sendall(chunk)
            except OSError:
                return

    def resize(self, cols, rows):
        self.resized.append((cols, rows))

    def close(self):
        for sock in (self.fd_socket, self.far):
            try:
                sock.close()
            except OSError:
                pass


def masked(payload: bytes, opcode: int = 0x2) -> bytes:
    head = bytearray([0x80 | opcode])
    if len(payload) < 126:
        head.append(0x80 | len(payload))
    else:
        head.append(0x80 | 126)
        head += struct.pack(">H", len(payload))
    mask = os.urandom(4)
    return bytes(head) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload))


class Browser:
    """The app.vrspi.com page's WebSocket to /attach, reduced to the wire."""

    def __init__(self, port, device_id):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        request = (
            f"GET /attach?device={device_id}&cols=80&rows=24 HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
            f"Origin: {OURS}\r\n{USER_HEADER}: {OWNER}\r\n\r\n"
        )
        self.sock.sendall(request.encode())
        self.buffer = b""
        while b"\r\n\r\n" not in self.buffer:
            self.buffer += self.sock.recv(4096)
        head, _, self.buffer = self.buffer.partition(b"\r\n\r\n")
        self.status = int(head.split()[1])

    def send(self, data: bytes) -> None:
        self.sock.sendall(masked(data))

    def read_until(self, needle: bytes, timeout=5.0) -> bytes:
        seen = b""
        deadline = time.monotonic() + timeout
        while needle not in seen and time.monotonic() < deadline:
            while len(self.buffer) < 2:
                self.buffer += self.sock.recv(65536)
            length = self.buffer[1] & 0x7F
            offset = 2
            if length == 126:
                while len(self.buffer) < 4:
                    self.buffer += self.sock.recv(65536)
                length = struct.unpack(">H", self.buffer[2:4])[0]
                offset = 4
            while len(self.buffer) < offset + length:
                self.buffer += self.sock.recv(65536)
            seen += self.buffer[offset:offset + length]
            self.buffer = self.buffer[offset + length:]
        return seen

    def close(self) -> None:
        try:
            self.sock.sendall(masked(b"", 0x8))
            self.sock.close()
        except OSError:
            pass


class UsageCase(RelayCase):
    def usage(self, month=None):
        path = self.root / "usage" / f"{month or self.relay.utc_month()}.json"
        return json.loads(path.read_text()) if path.exists() else {}


class MeteredSessionMath(UsageCase):
    def test_seconds_are_whole_exact_and_never_counted_twice(self):
        session = self.relay.MeteredSession(OWNER, opened=1000.0)
        self.assertEqual(session.drain(1000.4)["session_seconds"], 0)
        self.assertEqual(session.drain(1061.9)["session_seconds"], 61)
        self.assertEqual(session.drain(1062.0)["session_seconds"], 1)
        # The fractions are not lost: 62 s in total, whatever the drains.
        self.assertEqual(session.credited_seconds, 62)

    def test_active_seconds_count_minutes_with_traffic_and_stay_below_session_seconds(self):
        session = self.relay.MeteredSession(OWNER, opened=0.0)
        session.moved("bytes_in", 3)
        first = session.drain(10.0)
        # One active minute, but only 10 s of session so far.
        self.assertEqual(first["active_seconds"], 10)
        self.assertEqual((first["bytes_in"], first["bytes_out"]), (3, 0))
        # Idle: nothing moved, no active time, bytes reset.
        idle = session.drain(3600.0)
        self.assertEqual(idle["active_seconds"], 0)
        self.assertEqual(idle["bytes_in"], 0)
        self.assertEqual(idle["session_seconds"], 3590)
        # The same wall-clock minute after a drain is not counted again.
        session.minutes.add(session.last_minute)
        self.assertEqual(session.drain(3700.0)["active_seconds"], 0)

    def test_zero_or_negative_lengths_are_ignored(self):
        session = self.relay.MeteredSession(OWNER, opened=0.0)
        session.moved("bytes_out", 0)
        self.assertEqual(session.minutes, set())


class MeterFiles(UsageCase):
    def test_flush_writes_the_contract_schema_privately(self):
        meter = self.relay.METER
        session = meter.start(OWNER)
        session.opened -= 125
        session.moved("bytes_in", 10)
        session.moved("bytes_out", 2000)
        meter.end(session)
        row = self.usage()[OWNER]
        self.assertEqual(
            set(row),
            {"session_seconds", "active_seconds", "sessions", "bytes_in", "bytes_out",
             "max_devices", "last_seen"},
        )
        self.assertEqual(row["sessions"], 1)
        self.assertEqual(row["session_seconds"], 125)
        self.assertEqual((row["bytes_in"], row["bytes_out"]), (10, 2000))
        self.assertLessEqual(row["active_seconds"], row["session_seconds"])
        self.assertAlmostEqual(row["last_seen"], time.time(), delta=5)
        path = self.root / "usage" / f"{self.relay.utc_month()}.json"
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual((self.root / "usage").stat().st_mode & 0o777, 0o700)
        self.assertEqual((self.root / "usage" / ".lock").stat().st_mode & 0o777, 0o600)

    def test_flushes_add_up_and_owners_stay_apart(self):
        meter = self.relay.METER
        for owner in (OWNER, OWNER, OTHER):
            meter.end(meter.start(owner))
        usage = self.usage()
        self.assertEqual(usage[OWNER]["sessions"], 2)
        self.assertEqual(usage[OTHER]["sessions"], 1)

    def test_open_sessions_are_credited_on_every_tick(self):
        meter = self.relay.METER
        session = meter.start(OWNER)
        session.opened -= 61
        meter.tick()
        self.assertEqual(self.usage()[OWNER]["session_seconds"], 61)
        session.opened -= 60
        meter.tick()
        self.assertEqual(self.usage()[OWNER]["session_seconds"], 121)
        meter.end(session)
        self.assertEqual(self.usage()[OWNER]["sessions"], 1)

    def test_a_session_across_the_month_boundary_is_split(self):
        meter = self.relay.METER
        original = self.relay.utc_month
        self.addCleanup(setattr, self.relay, "utc_month", original)
        self.relay.utc_month = lambda at=None: "2026-11"
        session = meter.start(OWNER)
        session.opened -= 30
        meter.tick()
        self.relay.utc_month = lambda at=None: "2026-12"
        session.opened -= 45
        meter.end(session)
        self.assertEqual(self.usage("2026-11")[OWNER]["session_seconds"], 30)
        self.assertEqual(self.usage("2026-11")[OWNER]["sessions"], 1)
        self.assertEqual(self.usage("2026-12")[OWNER]["session_seconds"], 45)
        # Counted once, in the month it opened.
        self.assertEqual(self.usage("2026-12")[OWNER]["sessions"], 0)

    def test_max_devices_follows_registration(self):
        self.register(name="one")
        self.register(name="two")
        self.relay.METER.flush()
        self.assertEqual(self.usage()[OWNER]["max_devices"], 2)
        status, mine = self.register(name="three")
        self.assertEqual(status, 200)
        self.request("DELETE", f"/api/devices/{mine['device_id']}")
        self.relay.METER.flush()
        # The most seen this month, not the current count.
        self.assertEqual(self.usage()[OWNER]["max_devices"], 3)

    def test_months_older_than_thirteen_are_pruned(self):
        directory = self.root / "usage"
        directory.mkdir()
        for month in ("2025-10", "2025-11", "2025-12", "2026-11", "notes"):
            (directory / f"{month}.json").write_text("{}")
        november_2026 = 1795000000  # 2026-11-17
        self.assertEqual(self.relay.utc_month(november_2026), "2026-11")
        self.relay.METER.prune(november_2026)
        self.assertEqual(
            sorted(path.name for path in directory.iterdir()),
            ["2025-11.json", "2025-12.json", "2026-11.json", "notes.json"],
        )

    def test_a_corrupt_month_is_moved_aside_not_overwritten(self):
        directory = self.root / "usage"
        directory.mkdir()
        path = directory / f"{self.relay.utc_month()}.json"
        path.write_text("{half a file")
        meter = self.relay.METER
        meter.end(meter.start(OWNER))
        self.assertEqual(self.usage()[OWNER]["sessions"], 1)
        aside = [p for p in directory.iterdir() if ".corrupt-" in p.name]
        self.assertEqual(len(aside), 1)
        self.assertEqual(aside[0].read_text(), "{half a file")

    def test_a_failed_write_keeps_the_counts_for_the_next_flush(self):
        blocker = self.root / "usage"
        blocker.write_text("not a directory")
        meter = self.relay.METER
        meter.end(meter.start(OWNER))
        meter.end(meter.start(OWNER))
        self.assertTrue(blocker.is_file())
        blocker.unlink()
        meter.flush()
        self.assertEqual(self.usage()[OWNER]["sessions"], 2)


class AttachIsMetered(UsageCase):
    def setUp(self):
        super().setUp()
        self.addCleanup(setattr, self.relay, "Bridge", self.relay.Bridge)
        self.relay.Bridge = EchoBridge

    def test_a_browser_session_is_counted_and_its_content_is_not(self):
        _, mine = self.register()
        self.online(mine["device_token"])
        browser = Browser(self.port, mine["device_id"])
        self.assertEqual(browser.status, 101)
        browser.send(SECRET.encode())
        self.assertIn(SECRET.encode(), browser.read_until(SECRET.encode()))
        browser.send(b"\x00resize:100,30")  # control, not terminal input
        browser.close()
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not self.usage().get(OWNER, {}).get("bytes_out"):
            time.sleep(0.05)
        row = self.usage()[OWNER]
        self.assertEqual(row["sessions"], 1)
        self.assertEqual(row["bytes_in"], len(SECRET))
        self.assertEqual(row["bytes_out"], len(SECRET))
        self.assertEqual(row["max_devices"], 1)
        # [R7] Nothing typed or shown reaches disk.
        for path in (self.root / "usage").iterdir():
            self.assertNotIn(SECRET, path.read_text())

    def test_public_listener_never_serves_internal(self):
        for path in ("/internal/usage", "/internal/usage?month=2026-11", "/internal", "/internal/"):
            status, _ = self.request(
                "GET", path, headers={"Authorization": f"Bearer {ADMIN_TOKEN}"}
            )
            self.assertEqual(status, 404, path)
            status, _ = self.request("GET", path, user=None)
            self.assertEqual(status, 404, path)


class AdminListener(UsageCase):
    def setUp(self):
        super().setUp()
        relay = self.relay
        for name, value in {"ADMIN_TOKEN": ADMIN_TOKEN, "ADMIN_FAILURES": relay.FailureLimiter()}.items():
            self.addCleanup(setattr, relay, name, getattr(relay, name))
            setattr(relay, name, value)
        relay.AdminHandler.log_message = lambda *args: None
        self.admin = ThreadingHTTPServer(("127.0.0.1", 0), relay.AdminHandler)
        self.admin.daemon_threads = True
        threading.Thread(target=self.admin.serve_forever, daemon=True).start()
        self.addCleanup(self.admin.server_close)
        self.addCleanup(self.admin.shutdown)

    def get(self, path, token=ADMIN_TOKEN, headers=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.admin.server_address[1], timeout=10)
        self.addCleanup(connection.close)
        sent = dict(headers or {})
        if token is not None:
            sent["Authorization"] = f"Bearer {token}"
        connection.request("GET", path, headers=sent)
        response = connection.getresponse()
        return response.status, json.loads(response.read() or b"null")

    def test_usage_needs_the_admin_token(self):
        for token in (None, "", "wrong", ADMIN_TOKEN + "x", ADMIN_TOKEN[:-1]):
            status, _ = self.get("/internal/usage", token=token)
            self.assertEqual(status, 401, token)
        # A signed-in user's identity header is not an admin token.
        status, _ = self.get("/internal/usage", token=None, headers={USER_HEADER: OWNER})
        self.assertEqual(status, 401)
        # Unauthenticated, every path looks the same.
        status, _ = self.get("/anything", token=None)
        self.assertEqual(status, 401)

    def test_a_short_configured_token_is_never_accepted(self):
        self.relay.ADMIN_TOKEN = "short-token"
        status, _ = self.get("/internal/usage", token="short-token")
        self.assertEqual(status, 401)

    def test_current_month_includes_open_sessions(self):
        meter = self.relay.METER
        session = meter.start(OWNER)
        session.opened -= 90
        status, body = self.get("/internal/usage")
        self.assertEqual(status, 200, body)
        self.assertEqual(body["month"], self.relay.utc_month())
        self.assertEqual(body["owners"][OWNER]["session_seconds"], 90)
        self.assertEqual(body["owners"][OWNER]["sessions"], 1)
        meter.end(session)

    def test_months_and_paths_are_validated(self):
        status, body = self.get("/internal/usage?month=1999-01")
        self.assertEqual((status, body["owners"]), (200, {}))
        for month in ("2026-13", "26-11", "../devices", "2026-11.json"):
            status, _ = self.get(f"/internal/usage?month={month}")
            self.assertEqual(status, 400, month)
        status, _ = self.get("/internal/devices")
        self.assertEqual(status, 404)

    def test_repeated_bad_tokens_are_rate_limited(self):
        for _ in range(10):
            self.get("/internal/usage", token="wrong")
        status, _ = self.get("/internal/usage")
        self.assertEqual(status, 429)

    def test_startup_refuses_an_admin_port_without_a_strong_token(self):
        relay = self.relay
        for name in ("ADMIN_PORT", "ADMIN_TOKEN"):
            self.addCleanup(setattr, relay, name, getattr(relay, name))
        relay.ADMIN_PORT, relay.ADMIN_TOKEN = 8788, "short"
        self.assertEqual(relay.main(), 2)
        relay.ADMIN_PORT, relay.ADMIN_TOKEN = relay.LISTEN_PORT, ADMIN_TOKEN
        self.assertEqual(relay.main(), 2)


if __name__ == "__main__":
    unittest.main()
