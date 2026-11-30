"""The relay hotfix (room_1 task_2): what stops another site, an oversized
frame, or a CDN from reaching a terminal on someone's machine.

These drive the real request handler over HTTP, as oauth2-proxy does (the
signed-in user arrives in a header), and the real frame reader over a socket
pair. The case that must never regress is the one the 2026-11-29 audit found
live: a WebSocket handshake to /attach from a page that is not ours.
"""

import base64
import hashlib
import http.client
import importlib.util
import os
import pathlib
import re
import shutil
import socket
import struct
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer

ROOT = pathlib.Path(__file__).resolve().parent.parent
RELAY = ROOT / "relay" / "vrspi_relay.py"
STATIC = ROOT / "relay" / "static"
USER_HEADER = "X-Forwarded-Preferred-Username"
OWNER = "vrspi33@gmail.com"
OURS = "https://app.vrspi.com"
UPGRADE = {
    "Upgrade": "websocket",
    "Connection": "Upgrade",
    "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==",
    "Sec-WebSocket-Version": "13",
}


def load_relay():
    os.environ.setdefault("VRSPI_RELAY_DEV_USER", "test")
    spec = importlib.util.spec_from_file_location("vrspi_relay_hotfix_test", RELAY)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def client_frame(payload: bytes, opcode: int = 0x2, masked: bool = True, fin: bool = True) -> bytes:
    head = bytearray([(0x80 if fin else 0) | opcode])
    mask_bit = 0x80 if masked else 0
    length = len(payload)
    if length < 126:
        head.append(mask_bit | length)
    elif length < 1 << 16:
        head.append(mask_bit | 126)
        head += struct.pack(">H", length)
    else:
        head.append(mask_bit | 127)
        head += struct.pack(">Q", length)
    if not masked:
        return bytes(head) + payload
    mask = b"\x11\x22\x33\x44"
    body = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
    return bytes(head) + mask + body


class RelayHotfix(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.relay = load_relay()

    def setUp(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="vh"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        (self.root / "dev").mkdir()
        relay = self.relay
        patches = {
            "TUNNEL_DIR": self.root / "t",
            "REGISTRY_PATH": self.root / "devices.json",
            "USER_HEADER": USER_HEADER,
            "ALLOWED_ORIGINS": frozenset({OURS}),
            "STATIC_DIR": STATIC,
            "REGISTRATION_OPEN": False,
        }
        for name, value in patches.items():
            self.addCleanup(setattr, relay, name, getattr(relay, name))
            setattr(relay, name, value)
        relay.Handler.log_message = lambda *args: None
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), relay.Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    def request(self, method, path, headers=None, user=OWNER, body=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.server.server_address[1], timeout=5)
        self.addCleanup(connection.close)
        sent = dict(headers or {})
        if user is not None:
            sent[USER_HEADER] = user
        connection.request(method, path, body=body, headers=sent)
        response = connection.getresponse()
        return response.status, dict(response.getheaders()), response.read()

    def device_socket(self):
        """A device id; the origin check runs before any device lookup."""
        return "a" * 32

    # -- /attach origin (audit finding 1) --------------------------------

    def test_attach_without_origin_is_refused(self):
        device = self.device_socket()
        status, _, _ = self.request("GET", f"/attach?device={device}", UPGRADE)
        self.assertEqual(status, 403)

    def test_attach_from_another_site_is_refused(self):
        device = self.device_socket()
        for origin in ("https://evil.example", "https://app.vrspi.com.evil.example", "null",
                       "http://app.vrspi.com", "https://vrspi.com"):
            status, _, _ = self.request("GET", f"/attach?device={device}", {**UPGRADE, "Origin": origin})
            self.assertEqual(status, 403, origin)

    def test_attach_marked_cross_site_by_the_browser_is_refused(self):
        device = self.device_socket()
        status, _, _ = self.request(
            "GET", f"/attach?device={device}",
            {**UPGRADE, "Origin": OURS, "Sec-Fetch-Site": "cross-site"},
        )
        self.assertEqual(status, 403)

    def test_attach_from_our_page_passes_the_origin_check(self):
        # An unknown device: 404 proves the request got past the origin check
        # without starting a client.
        status, _, _ = self.request(
            "GET", "/attach?device=" + "b" * 32, {**UPGRADE, "Origin": OURS + "/"}
        )
        self.assertEqual(status, 404)

    # -- API origin and registration --------------------------------------

    def test_closed_registration_writes_nothing(self):
        status, _, body = self.request(
            "POST", "/api/devices/register",
            {"Content-Type": "application/json"}, body=b'{"name":"mac","public_key":"x"}',
        )
        self.assertEqual(status, 503, body)
        self.assertFalse((self.root / "devices.json").exists())

    def test_api_refuses_foreign_origins_but_allows_the_cli(self):
        headers = {"Content-Type": "application/json"}
        status, _, _ = self.request(
            "DELETE", "/api/devices/" + "a" * 32, {**headers, "Origin": "https://evil.example"}
        )
        self.assertEqual(status, 403)
        status, _, _ = self.request(
            "DELETE", "/api/devices/" + "a" * 32, {**headers, "Sec-Fetch-Site": "cross-site"}
        )
        self.assertEqual(status, 403)
        # No Origin: the CLI with a bearer token. Not found, not forbidden.
        status, _, _ = self.request("DELETE", "/api/devices/" + "a" * 32, headers)
        self.assertEqual(status, 404)
        status, _, _ = self.request("DELETE", "/api/devices/" + "a" * 32, {**headers, "Origin": OURS})
        self.assertEqual(status, 404)

    # -- page, static files, headers (audit finding 7) ---------------------

    def test_page_is_served_with_a_strict_policy(self):
        status, headers, body = self.request("GET", "/")
        self.assertEqual(status, 200)
        self.assertEqual(headers["Content-Type"], "text/html; charset=utf-8")
        csp = headers["Content-Security-Policy"]
        self.assertIn("default-src 'none'", csp)
        self.assertIn("script-src 'self';", csp)
        self.assertNotIn("unsafe-eval", csp)
        self.assertNotRegex(csp, r"script-src[^;]*unsafe-inline")
        self.assertIn("frame-ancestors 'none'", csp)
        self.assertIn("connect-src 'self' wss://app.vrspi.com", csp)
        self.assertEqual(headers["X-Content-Type-Options"], "nosniff")
        self.assertEqual(headers["X-Frame-Options"], "DENY")
        page = body.decode()
        # Nothing from another host, and no inline script for the CSP to block.
        self.assertNotRegex(page, r"(src|href)=\"(https?:)?//")
        self.assertEqual(re.findall(r"<script(?![^>]*\bsrc=)[^>]*>", page), [])

    def test_every_response_carries_the_policy(self):
        for path in ("/api/devices", "/nope", "/static/app.js"):
            _, headers, _ = self.request("GET", path)
            self.assertIn("Content-Security-Policy", headers, path)
        _, headers, _ = self.request("GET", "/", user=None)
        self.assertIn("Content-Security-Policy", headers)

    def test_vendored_scripts_match_their_integrity_pins(self):
        page = (STATIC / "index.html").read_text()
        pins = re.findall(r'(?:src|href)="static/([^"]+)" integrity="sha384-([^"]+)"', page)
        self.assertEqual(
            sorted(name for name, _ in pins),
            ["vendor/xterm-5.3.0.css", "vendor/xterm-5.3.0.js", "vendor/xterm-addon-fit-0.8.0.js"],
        )
        for name, expected in pins:
            digest = base64.b64encode(hashlib.sha384((STATIC / name).read_bytes()).digest()).decode()
            self.assertEqual(digest, expected, f"{name} changed without its integrity pin")
            status, _, body = self.request("GET", "/static/" + name)
            self.assertEqual(status, 200, name)
            self.assertEqual(body, (STATIC / name).read_bytes())

    def test_static_files_cannot_escape_their_folder(self):
        for path in (
            "/static/../vrspi_relay.py",
            "/static/%2e%2e/vrspi_relay.py",
            "/static/vendor/../../vrspi_relay.py",
            "/static/.hidden.js",
            "/static/app.py",
            "/static//app.js",
            "/static/vendor%2fxterm-5.3.0.js",
        ):
            status, _, _ = self.request("GET", path)
            self.assertEqual(status, 404, path)

    def test_static_symlink_out_of_the_folder_is_refused(self):
        static = self.root / "static"
        shutil.copytree(STATIC, static)
        secret = self.root / "secret.js"
        secret.write_text("secret")
        (static / "leak.js").symlink_to(secret)
        self.relay.STATIC_DIR = static
        status, _, _ = self.request("GET", "/static/leak.js")
        self.assertEqual(status, 404)

    def test_static_needs_a_signed_in_user(self):
        status, _, _ = self.request("GET", "/static/app.js", user=None)
        self.assertEqual(status, 401)

    # -- WebSocket frames (audit finding: unbounded frames) ----------------

    def read(self, data: bytes, limit=None):
        left, right = socket.socketpair()
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        right.settimeout(5)

        # From a thread: a frame bigger than the socket buffer would block a
        # writer that waits for the reader to start.
        def write():
            try:
                left.sendall(data)
                left.shutdown(socket.SHUT_WR)
            except OSError:
                pass  # the reader refused the frame and stopped reading

        threading.Thread(target=write, daemon=True).start()
        return self.relay.ws_read(right, limit)

    def test_a_normal_masked_frame_is_read(self):
        self.assertEqual(self.read(client_frame(b"ls\r")), (0x2, b"ls\r"))
        big = os.urandom(70000)
        self.assertEqual(self.read(client_frame(big)), (0x2, big))

    def test_an_oversized_frame_is_refused_from_its_header(self):
        # Only the header is sent: the relay must not wait for 2^40 bytes.
        header = bytes([0x82, 0x80 | 127]) + struct.pack(">Q", 1 << 40)
        with self.assertRaises(self.relay.WsProtocolError) as raised:
            self.read(header)
        self.assertEqual(raised.exception.code, 1009)
        with self.assertRaises(self.relay.WsProtocolError):
            self.read(client_frame(b"x" * 2048), limit=1024)

    def test_unmasked_and_unknown_frames_are_refused(self):
        with self.assertRaises(self.relay.WsProtocolError) as raised:
            self.read(client_frame(b"hi", masked=False))
        self.assertEqual(raised.exception.code, 1002)
        with self.assertRaises(self.relay.WsProtocolError):
            self.read(client_frame(b"hi", opcode=0x3))
        with self.assertRaises(self.relay.WsProtocolError):
            self.read(client_frame(b"p" * 126, opcode=0x9))  # control frame over 125
        with self.assertRaises(self.relay.WsProtocolError):
            self.read(client_frame(b"p", opcode=0x9, fin=False))  # fragmented control

    def test_a_peer_that_hangs_up_mid_frame_ends_the_read(self):
        self.assertIsNone(self.read(client_frame(b"hello")[:4]))


if __name__ == "__main__":
    unittest.main()
