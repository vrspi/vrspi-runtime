"""Shared fixtures for the relay tests: a relay on a free port with its state in
temporary directories, and a fake device that speaks the v2 tunnel protocol
over a raw socket (spec: .local/prd/vrspi-browser-connect.md, "Spec v2").
"""

import base64
import http.client
import importlib.util
import json
import os
import pathlib
import secrets
import shutil
import socket
import struct
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer

ROOT = pathlib.Path(__file__).resolve().parent.parent
RELAY_PATH = ROOT / "relay" / "vrspi_relay.py"
STATIC = ROOT / "relay" / "static"
USER_HEADER = "X-Forwarded-Email"
OWNER = "vrspi33@gmail.com"
OTHER = "someone@else.com"
OURS = "https://app.vrspi.com"
VERSION = "0.9.8"

OPEN, OPEN_OK, OPEN_FAIL, DATA, WINDOW, CLOSE = 1, 2, 3, 4, 5, 6

_RELAY = None


def relay_module():
    """One relay module per test process; each test patches what it needs."""
    global _RELAY
    if _RELAY is None:
        os.environ.setdefault("VRSPI_RELAY_DEV_USER", "test")
        spec = importlib.util.spec_from_file_location("vrspi_relay_under_test", RELAY_PATH)
        module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = module
        spec.loader.exec_module(module)
        module.log = lambda message: None
        module.Handler.log_message = lambda *args: None
        _RELAY = module
    return _RELAY


def install_id() -> str:
    return secrets.token_hex(16)


class RelayCase(unittest.TestCase):
    """A running relay with an empty registry and no live tunnels."""

    patches: dict = {}

    def setUp(self):
        relay = self.relay = relay_module()
        # Short paths: a Unix socket path is limited to about 104 bytes on macOS.
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="vr", dir="/tmp"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.registry = self.root / "devices.json"
        patches = {
            "REGISTRY_PATH": self.registry,
            "TUNNEL_DIR": self.root / "t",
            "USER_HEADER": USER_HEADER,
            "ALLOWED_ORIGINS": frozenset({OURS}),
            "STATIC_DIR": STATIC,
            "REGISTRATION_OPEN": True,
            "MIN_DEVICE_VERSION": VERSION,
            "MAX_DEVICES_PER_OWNER": 10,
            "MAX_TUNNELS": 256,
            "OPEN_DEADLINE": 5.0,
            "IDLE_TIMEOUT": 75.0,
            "TUNNEL_URL": "wss://app.vrspi.com/api/devices/tunnel",
            "LOGIN_FAILURES": relay.FailureLimiter(),
            # Usage lands next to the registry, in this test's own directory.
            "METER": relay.Meter(),
            "USAGE_DIR": "",
            **self.patches,
        }
        for name, value in patches.items():
            self.addCleanup(setattr, relay, name, getattr(relay, name))
            setattr(relay, name, value)
        relay.prepare_tunnel_dir()
        self.addCleanup(self.close_all_tunnels)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), relay.Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.port = self.server.server_address[1]

    def close_all_tunnels(self):
        with self.relay._LIVE_LOCK:
            tunnels = list(self.relay.LIVE_TUNNELS.values())
        for tunnel in tunnels:
            tunnel.close(1001, "test over")

    # -- HTTP --

    def request(self, method, path, body=None, user=OWNER, headers=None, raw=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        self.addCleanup(connection.close)
        sent = dict(headers or {})
        if user is not None:
            sent[USER_HEADER] = user
        payload = raw
        if body is not None:
            payload = json.dumps(body).encode()
            sent.setdefault("Content-Type", "application/json")
        connection.request(method, path, body=payload, headers=sent)
        response = connection.getresponse()
        data = response.read()
        try:
            parsed = json.loads(data) if data else None
        except json.JSONDecodeError:
            parsed = data
        return response.status, parsed

    def register(self, user=OWNER, name="mac", install=None, headers=None):
        body = {"name": name, "install_id": install or install_id()}
        return self.request("POST", "/api/devices/register", body, user=user, headers=headers)

    def devices(self, user=OWNER):
        status, body = self.request("GET", "/api/devices", user=user)
        self.assertEqual(status, 200, body)
        return body["devices"]

    # -- tunnels --

    def device(self, token, **kwargs):
        device = FakeDevice(self.port, token, **kwargs)
        self.addCleanup(device.close)
        return device

    def online(self, token, **kwargs):
        device = self.device(token, **kwargs)
        self.assertEqual(device.status, 101, device.body)
        return device

    def local_client(self, device_id):
        """What a Bridge's `vrspi client` does: connect to the tunnel socket."""
        client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        client.settimeout(5)
        client.connect(str(self.root / "t" / f"{device_id}.sock"))
        self.addCleanup(client.close)
        return client


class FakeDevice:
    """A Vrspi server's tunnel, reduced to the wire protocol."""

    def __init__(self, port, token, version=VERSION, subprotocol="vrspi-tunnel.1",
                 extra_headers=None, token_header="X-Vrspi-Device-Token"):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        headers = {
            "Host": f"127.0.0.1:{port}",
            "Upgrade": "websocket",
            "Connection": "Upgrade",
            "Sec-WebSocket-Key": key,
            "Sec-WebSocket-Version": "13",
        }
        if subprotocol:
            headers["Sec-WebSocket-Protocol"] = subprotocol
        if version:
            headers["X-Vrspi-Version"] = version
        if token:
            headers[token_header] = f"Bearer {token}" if token_header == "Authorization" else token
        headers.update(extra_headers or {})
        request = "GET /api/devices/tunnel HTTP/1.1\r\n" + "".join(
            f"{name}: {value}\r\n" for name, value in headers.items()
        ) + "\r\n"
        self.sock.sendall(request.encode())
        self.buffer = b""
        head = self._read_until(b"\r\n\r\n")
        lines = head.decode("latin-1").split("\r\n")
        self.status = int(lines[0].split()[1])
        self.headers = {}
        for line in lines[1:]:
            if ":" in line:
                name, _, value = line.partition(":")
                self.headers[name.strip().lower()] = value.strip()
        self.body = None
        if self.status != 101:
            length = int(self.headers.get("content-length", "0"))
            raw = self._read_exactly(length)
            try:
                self.body = json.loads(raw)
            except ValueError:
                self.body = raw

    # -- raw I/O --

    def _read_until(self, marker):
        while marker not in self.buffer:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("closed during handshake")
            self.buffer += chunk
        head, _, self.buffer = self.buffer.partition(marker)
        return head

    def _read_exactly(self, count):
        while len(self.buffer) < count:
            chunk = self.sock.recv(65536)
            if not chunk:
                return None
            self.buffer += chunk
        data, self.buffer = self.buffer[:count], self.buffer[count:]
        return data

    def send_frame(self, payload, opcode=0x2, fin=True, masked=True):
        head = bytearray([(0x80 if fin else 0) | opcode])
        bit = 0x80 if masked else 0
        length = len(payload)
        if length < 126:
            head.append(bit | length)
        elif length < 1 << 16:
            head.append(bit | 126)
            head += struct.pack(">H", length)
        else:
            head.append(bit | 127)
            head += struct.pack(">Q", length)
        if masked:
            mask = os.urandom(4)
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            head += mask
        self.sock.sendall(bytes(head) + payload)

    def send(self, kind, stream_id, payload=b""):
        self.send_frame(struct.pack(">BI", kind, stream_id) + payload)

    def read_frame(self, timeout=5):
        """(opcode, payload), or None when the relay hangs up."""
        self.sock.settimeout(timeout)
        head = self._read_exactly(2)
        if head is None:
            return None
        opcode, length = head[0] & 0x0F, head[1] & 0x7F
        if length == 126:
            length = struct.unpack(">H", self._read_exactly(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", self._read_exactly(8))[0]
        payload = self._read_exactly(length) if length else b""
        return opcode, payload

    def next(self, timeout=5):
        """The next tunnel event: ("msg", kind, stream_id, payload),
        ("close", code) or ("eof",). Pongs are skipped."""
        while True:
            frame = self.read_frame(timeout)
            if frame is None:
                return ("eof",)
            opcode, payload = frame
            if opcode == 0x8:
                code = struct.unpack(">H", payload[:2])[0] if len(payload) >= 2 else None
                return ("close", code)
            if opcode == 0xA:
                continue
            kind, stream_id = struct.unpack(">BI", payload[:5])
            return ("msg", kind, stream_id, payload[5:])

    def expect(self, kind, timeout=5):
        event = self.next(timeout)
        assert event[0] == "msg" and event[1] == kind, f"expected message {kind}, got {event}"
        return event[2], event[3]

    def close_code(self, timeout=5):
        while True:
            event = self.next(timeout)
            if event[0] == "close":
                return event[1]
            if event[0] == "eof":
                return None

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass
