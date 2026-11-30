#!/usr/bin/env python3
"""Local relay v2 for end-to-end tests (room_1 task_16).

Runs relay/vrspi_relay.py on 127.0.0.1 with a stub owner instead of
oauth2-proxy, plus the two clients a test needs:

  serve        the relay, in the foreground (state in --dir, default /tmp/vrspi-dev-relay)
  register     POST /api/devices/register as the stub owner; prints the JSON
  attach       open /attach like the app.vrspi.com page and check a shell answers
  fake-device  a device tunnel that ends each stream at a local client socket
               (stands in for the Vrspi server's tunnel until task_10 lands)
  e2e          all of it, self-contained: an isolated Vrspi server with one
               shell, the relay, a device tunnel, a browser session that runs
               a command, then revoke and check the session ends

Everything is local: nothing here talks to app.vrspi.com, Keycloak or the
operator's running Vrspi session. Standard library only, like the relay.
"""

from __future__ import annotations

import argparse
import base64
import http.client
import json
import os
import random
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
RELAY = REPO / "relay" / "vrspi_relay.py"
DEFAULT_DIR = Path(os.environ.get("VRSPI_DEV_RELAY_DIR", "/tmp/vrspi-dev-relay"))
DEFAULT_PORT = int(os.environ.get("VRSPI_DEV_RELAY_PORT", "8790"))
DEFAULT_USER = os.environ.get("VRSPI_DEV_RELAY_USER", "dev@vrspi.local")

OPEN, OPEN_OK, OPEN_FAIL, DATA, WINDOW, CLOSE = 1, 2, 3, 4, 5, 6
CREDIT = 256 * 1024
CHUNK = 65536 - 5
ANSI = re.compile(rb"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Z0-9]|\x1b[=>78]")
# Variables that point a vrspi process at the operator's live session.
SESSION_VARS = re.compile(r"^(VRSPI|HERDR)_")


def vrspi_bin(explicit: str | None) -> str:
    for candidate in (explicit, os.environ.get("VRSPI_DEV_BIN"), str(REPO / "target" / "debug" / "vrspi")):
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return str(Path(candidate).resolve())
    found = shutil.which("vrspi")
    if not found:
        sys.exit("dev-relay: no vrspi binary; pass --bin or set VRSPI_DEV_BIN")
    return found


def clean_env(**extra: str) -> dict[str, str]:
    """This process's environment without anything naming a live session."""
    env = {key: value for key, value in os.environ.items() if not SESSION_VARS.match(key)}
    env.update(extra)
    return env


def load_state(directory: Path) -> dict:
    try:
        return json.loads((directory / "state.json").read_text())
    except (OSError, ValueError):
        sys.exit(f"dev-relay: no relay state in {directory}; start one with `scripts/dev-relay.sh serve`")


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


# -- serve ---------------------------------------------------------------------


def relay_env(directory: Path, port: int, user: str, binary: str, min_version: str) -> dict[str, str]:
    return clean_env(
        VRSPI_RELAY_HOST="127.0.0.1",
        VRSPI_RELAY_PORT=str(port),
        # The stub owner: every browser and API request is this user, as if
        # oauth2-proxy had signed it in. The tunnel route ignores it anyway.
        VRSPI_RELAY_DEV_USER=user,
        VRSPI_RELAY_ORIGINS=f"http://127.0.0.1:{port},http://localhost:{port}",
        VRSPI_RELAY_REGISTRY=str(directory / "devices.json"),
        VRSPI_RELAY_TUNNEL_DIR=str(directory / "t"),
        VRSPI_RELAY_TUNNEL_URL=f"ws://127.0.0.1:{port}/api/devices/tunnel",
        VRSPI_RELAY_MIN_DEVICE_VERSION=min_version,
        VRSPI_RELAY_BIN=binary,
    )


def cmd_serve(args) -> int:
    directory = Path(args.dir)
    if directory.exists() and not args.keep:
        shutil.rmtree(directory)
    directory.mkdir(parents=True, exist_ok=True)
    binary = vrspi_bin(args.bin)
    url = f"http://127.0.0.1:{args.port}"
    (directory / "state.json").write_text(
        json.dumps({"url": url, "port": args.port, "user": args.user, "pid": os.getpid()}, indent=2)
    )
    print(
        f"dev relay: {url}  owner={args.user}  state={directory}\n"
        f"  browser client for /attach: {binary} client\n"
        f"  device side (task_10):      VRSPI_RELAY_URL={url} vrspi device connect\n"
        f"  register by hand:           scripts/dev-relay.sh register --name mac\n"
        f"  check a session:            scripts/dev-relay.sh attach\n",
        flush=True,
    )
    env = relay_env(directory, args.port, args.user, binary, args.min_version)
    os.execve(sys.executable, [sys.executable, "-u", str(RELAY)], env)
    return 0


# -- HTTP and WebSocket clients ------------------------------------------------


def http_json(state: dict, method: str, path: str, body: dict | None = None) -> tuple[int, object]:
    connection = http.client.HTTPConnection("127.0.0.1", state["port"], timeout=15)
    try:
        payload = json.dumps(body).encode() if body is not None else None
        headers = {"Content-Type": "application/json"} if body is not None else {}
        connection.request(method, path, body=payload, headers=headers)
        response = connection.getresponse()
        data = response.read()
        try:
            return response.status, json.loads(data) if data else None
        except ValueError:
            return response.status, data.decode(errors="replace")
    finally:
        connection.close()


class WebSocket:
    """A client WebSocket over a raw socket: masked frames out, plain in."""

    def __init__(self, port: int, path: str, headers: dict[str, str]) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=15)
        key = base64.b64encode(os.urandom(16)).decode()
        request = {
            "Host": f"127.0.0.1:{port}",
            "Upgrade": "websocket",
            "Connection": "Upgrade",
            "Sec-WebSocket-Key": key,
            "Sec-WebSocket-Version": "13",
            **headers,
        }
        self.sock.sendall(
            (f"GET {path} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in request.items()) + "\r\n").encode()
        )
        self.buffer = b""
        head = self._until(b"\r\n\r\n")
        lines = head.decode("latin-1").split("\r\n")
        self.status = int(lines[0].split()[1])
        self.headers = {
            name.strip().lower(): value.strip()
            for name, _, value in (line.partition(":") for line in lines[1:] if ":" in line)
        }
        self.body = b""
        if self.status != 101:
            length = int(self.headers.get("content-length", "0"))
            self.body = self._exactly(length) or b""
        self.send_lock = threading.Lock()

    def _until(self, marker: bytes) -> bytes:
        while marker not in self.buffer:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("closed during the handshake")
            self.buffer += chunk
        head, _, self.buffer = self.buffer.partition(marker)
        return head

    def _exactly(self, count: int) -> bytes | None:
        while len(self.buffer) < count:
            chunk = self.sock.recv(65536)
            if not chunk:
                return None
            self.buffer += chunk
        data, self.buffer = self.buffer[:count], self.buffer[count:]
        return data

    def send(self, payload: bytes, opcode: int = 0x2) -> None:
        head = bytearray([0x80 | opcode])
        length = len(payload)
        if length < 126:
            head.append(0x80 | length)
        elif length < 1 << 16:
            head += bytes([0x80 | 126]) + struct.pack(">H", length)
        else:
            head += bytes([0x80 | 127]) + struct.pack(">Q", length)
        mask = os.urandom(4)
        masked = (int.from_bytes(payload, "big") ^ int.from_bytes((mask * (length // 4 + 1))[:length], "big")).to_bytes(length, "big") if length else b""
        with self.send_lock:
            self.sock.sendall(bytes(head) + mask + masked)

    def recv(self, timeout: float | None = None) -> tuple[int, bytes] | None:
        """(opcode, payload), or None when the server hangs up."""
        self.sock.settimeout(timeout)
        head = self._exactly(2)
        if head is None:
            return None
        length = head[1] & 0x7F
        if length == 126:
            length = struct.unpack(">H", self._exactly(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", self._exactly(8))[0]
        payload = self._exactly(length) if length else b""
        if payload is None:
            return None
        return head[0] & 0x0F, payload

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


# -- register ------------------------------------------------------------------


def cmd_register(args) -> int:
    state = load_state(Path(args.dir))
    install_id = args.install_id or os.urandom(16).hex()
    status, body = http_json(state, "POST", "/api/devices/register", {"name": args.name, "install_id": install_id})
    print(json.dumps({"status": status, "install_id": install_id, **(body if isinstance(body, dict) else {"body": body})}, indent=2))
    return 0 if status == 200 else 1


# -- attach (the browser) ------------------------------------------------------


class BrowserSession:
    """What app.vrspi.com's page does: /attach with our Origin, then bytes."""

    def __init__(self, state: dict, device_id: str, cols: int = 120, rows: int = 40) -> None:
        self.ws = WebSocket(
            state["port"],
            f"/attach?device={device_id}&cols={cols}&rows={rows}",
            {"Origin": state["url"]},
        )
        if self.ws.status != 101:
            raise RuntimeError(f"/attach answered {self.ws.status}: {self.ws.body[:200]!r}")
        self.output = bytearray()
        self.closed = threading.Event()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        try:
            while True:
                frame = self.ws.recv(None)
                if frame is None or frame[0] == 0x8:
                    break
                if frame[0] in (0x1, 0x2, 0x0):
                    self.output += frame[1]
        except OSError:
            pass
        self.closed.set()

    def text(self) -> str:
        return ANSI.sub(b"", bytes(self.output)).decode(errors="replace")

    def type(self, data: str) -> None:
        self.ws.send(data.encode())

    def wait_for(self, needle: str, timeout: float) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if needle in self.text():
                return True
            if self.closed.is_set():
                return needle in self.text()
            time.sleep(0.1)
        return False

    def reaches_shell(self, timeout: float = 20.0) -> bool:
        """Runs arithmetic the shell must evaluate: the answer only appears if
        a real shell ran it, never from the terminal echoing what was typed."""
        a, b = random.randint(1000, 4999), random.randint(1000, 4999)
        marker = f"VRSPI_E2E_{a + b}"
        time.sleep(1.5)  # let the client draw its first frame
        self.type(f"echo VRSPI_E2E_$(({a}+{b}))\r")
        return self.wait_for(marker, timeout)

    def close(self) -> None:
        self.ws.close()


def pick_device(state: dict, wanted: str | None) -> str:
    status, body = http_json(state, "GET", "/api/devices")
    if status != 200:
        sys.exit(f"dev-relay: /api/devices answered {status}: {body}")
    devices = body["devices"]
    if wanted:
        return wanted
    online = [device["id"] for device in devices if device["connected"]]
    if len(online) != 1:
        sys.exit(f"dev-relay: {len(online)} devices online; pass --device (devices: {devices})")
    return online[0]


def cmd_attach(args) -> int:
    state = load_state(Path(args.dir))
    device_id = pick_device(state, args.device)
    session = BrowserSession(state, device_id)
    try:
        ok = session.reaches_shell(args.timeout)
    finally:
        session.close()
    if ok:
        print(f"ok: /attach to {device_id} reached a shell")
        return 0
    print(f"FAIL: no shell answered on {device_id}; last output:\n{session.text()[-1500:]}")
    return 1


# -- fake device (stands in for task_10) --------------------------------------


class FakeDevice:
    """The device end of the tunnel: each OPEN becomes a connection to a local
    client socket, pumped both ways with the spec's flow control."""

    def __init__(self, state: dict, token: str, target: str, version: str) -> None:
        self.target = target
        self.ws = WebSocket(
            state["port"],
            "/api/devices/tunnel",
            {
                "X-Vrspi-Device-Token": token,
                "Sec-WebSocket-Protocol": "vrspi-tunnel.1",
                "X-Vrspi-Version": version,
            },
        )
        self.streams: dict[int, dict] = {}
        self.lock = threading.Lock()
        self.close_code: int | None = None
        self.done = threading.Event()

    @property
    def status(self) -> int:
        return self.ws.status

    def message(self, kind: int, stream_id: int, payload: bytes = b"") -> None:
        try:
            self.ws.send(struct.pack(">BI", kind, stream_id) + payload)
        except OSError:
            pass

    def run(self) -> None:
        threading.Thread(target=self._ping, daemon=True).start()
        try:
            while True:
                frame = self.ws.recv(None)
                if frame is None:
                    break
                opcode, payload = frame
                if opcode == 0x8:
                    self.close_code = struct.unpack(">H", payload[:2])[0] if len(payload) >= 2 else None
                    break
                if opcode != 0x2 or len(payload) < 5:
                    continue
                kind, stream_id = struct.unpack(">BI", payload[:5])
                self._handle(kind, stream_id, payload[5:])
        except OSError:
            pass
        finally:
            with self.lock:
                streams = list(self.streams.values())
                self.streams.clear()
            for stream in streams:
                self._shut(stream)
            self.done.set()

    def _ping(self) -> None:
        while not self.done.wait(20):
            try:
                self.ws.send(b"hb", 0x9)
            except OSError:
                return

    def _handle(self, kind: int, stream_id: int, payload: bytes) -> None:
        if kind == OPEN:
            local = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                local.connect(self.target)
            except OSError:
                local.close()
                self.message(OPEN_FAIL, stream_id, bytes([1]))
                return
            stream = {"sock": local, "credit": CREDIT, "cond": threading.Condition(), "closed": False}
            with self.lock:
                self.streams[stream_id] = stream
            self.message(OPEN_OK, stream_id)
            threading.Thread(target=self._pump, args=(stream_id, stream), daemon=True).start()
            return
        with self.lock:
            stream = self.streams.get(stream_id)
        if stream is None:
            return
        if kind == DATA:
            try:
                stream["sock"].sendall(payload)
            except OSError:
                self._end(stream_id, 1)
                return
            self.message(WINDOW, stream_id, struct.pack(">I", len(payload)))
        elif kind == WINDOW and len(payload) == 4:
            with stream["cond"]:
                stream["credit"] += struct.unpack(">I", payload)[0]
                stream["cond"].notify_all()
        elif kind == CLOSE:
            self._end(stream_id, None)

    def _pump(self, stream_id: int, stream: dict) -> None:
        while True:
            with stream["cond"]:
                while stream["credit"] <= 0 and not stream["closed"]:
                    stream["cond"].wait(1)
                if stream["closed"]:
                    return
                budget = min(CHUNK, stream["credit"])
            try:
                chunk = stream["sock"].recv(budget)
            except OSError:
                chunk = b""
            if not chunk:
                self._end(stream_id, 1)
                return
            with stream["cond"]:
                stream["credit"] -= len(chunk)
            self.message(DATA, stream_id, chunk)

    def _shut(self, stream: dict) -> None:
        with stream["cond"]:
            stream["closed"] = True
            stream["cond"].notify_all()
        try:
            stream["sock"].shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        stream["sock"].close()

    def _end(self, stream_id: int, reason: int | None) -> None:
        with self.lock:
            stream = self.streams.pop(stream_id, None)
        if stream is None:
            return
        self._shut(stream)
        if reason is not None:
            self.message(CLOSE, stream_id, bytes([reason]))

    def close(self) -> None:
        self.ws.close()


def cmd_fake_device(args) -> int:
    state = load_state(Path(args.dir))
    device = FakeDevice(state, args.token, args.target, args.version)
    if device.status != 101:
        print(f"tunnel refused: {device.status} {device.ws.body[:200]!r}")
        return 1
    print(f"fake device online; streams go to {args.target}", flush=True)
    device.run()
    print(f"tunnel closed with {device.close_code}")
    return 0


# -- e2e -----------------------------------------------------------------------


class IsolatedServer:
    """A throwaway Vrspi server in its own config and sockets, with one shell
    workspace, so the test never touches the operator's session."""

    def __init__(self, binary: str, root: Path) -> None:
        self.binary = binary
        self.root = root
        self.api = root / "api.sock"
        self.client = root / "api-client.sock"
        self.env = clean_env(
            XDG_CONFIG_HOME=str(root / "cfg"),
            XDG_STATE_HOME=str(root / "state"),
            SHELL="/bin/sh",
            TERM="xterm-256color",
            VRSPI_SOCKET_PATH=str(self.api),
        )
        self.process = subprocess.Popen(
            [binary, "server"], env=self.env, cwd=str(root),
            stdout=open(root / "server.out", "wb"), stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 20
        while not self.client.exists():
            if time.monotonic() > deadline or self.process.poll() is not None:
                raise RuntimeError(f"vrspi server did not start; see {root / 'server.out'}")
            time.sleep(0.1)
        created = subprocess.run(
            [binary, "workspace", "create", "--cwd", str(root), "--label", "e2e", "--focus"],
            env=self.env, capture_output=True, text=True, timeout=20,
        )
        if created.returncode != 0:
            raise RuntimeError(f"workspace create failed: {created.stderr.strip()}")

    def stop(self) -> None:
        subprocess.run([self.binary, "server", "stop"], env=self.env, capture_output=True, timeout=20)
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()


def cmd_e2e(args) -> int:
    binary = vrspi_bin(args.bin)
    # Short: Unix socket paths are limited to about 104 bytes on macOS.
    root = Path(tempfile.mkdtemp(prefix="vde", dir="/tmp"))
    port = free_port()
    relay_dir = root / "relay"
    relay_dir.mkdir()
    state = {"url": f"http://127.0.0.1:{port}", "port": port, "user": args.user}
    (relay_dir / "state.json").write_text(json.dumps(state))
    steps: list[str] = []
    server = relay = device = session = None

    def step(text: str) -> None:
        steps.append(text)
        print(f"  ok  {text}", flush=True)

    try:
        server = IsolatedServer(binary, root)
        step(f"isolated vrspi server with one shell ({binary})")
        relay = subprocess.Popen(
            [sys.executable, "-u", str(RELAY)],
            env=relay_env(relay_dir, port, args.user, binary, "0.0.0"),
            stdout=open(root / "relay.out", "wb"), stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 15
        while True:
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                break
            except OSError:
                if time.monotonic() > deadline or relay.poll() is not None:
                    raise RuntimeError(f"relay did not start; see {root / 'relay.out'}")
                time.sleep(0.1)
        step(f"relay v2 on {state['url']} as {args.user}")
        status, body = http_json(state, "POST", "/api/devices/register", {"name": "e2e", "install_id": os.urandom(16).hex()})
        if status != 200:
            raise RuntimeError(f"register answered {status}: {body}")
        device_id, token = body["device_id"], body["device_token"]
        step(f"registered device {device_id}")
        device = FakeDevice(state, token, str(server.client), "0.9.8")
        if device.status != 101:
            raise RuntimeError(f"tunnel refused: {device.status} {device.ws.body!r}")
        threading.Thread(target=device.run, daemon=True).start()
        step("device tunnel online")
        session = BrowserSession(state, device_id)
        if not session.reaches_shell(args.timeout):
            raise RuntimeError(f"no shell answered through /attach; last output:\n{session.text()[-1500:]}")
        step("browser session through /attach ran a command in the device's shell")
        status, _ = http_json(state, "DELETE", f"/api/devices/{device_id}")
        if status != 200:
            raise RuntimeError(f"revoke answered {status}")
        if not device.done.wait(10) or device.close_code != 4401:
            raise RuntimeError(f"tunnel not closed with 4401 after revoke (got {device.close_code})")
        step("revoke closed the tunnel with 4401")
        if not session.closed.wait(15):
            raise RuntimeError("browser session still open after revoke")
        step("revoke ended the browser session")
        print(f"e2e passed ({len(steps)} steps); logs kept in {root}")
        return 0
    except Exception as error:  # noqa: BLE001 - report any failure as the result
        print(f"e2e FAILED after {len(steps)} steps: {error}\nlogs: {root}")
        return 1
    finally:
        if session is not None:
            session.close()
        if device is not None:
            device.close()
        if relay is not None:
            relay.send_signal(signal.SIGTERM)
            try:
                relay.wait(timeout=5)
            except subprocess.TimeoutExpired:
                relay.kill()
        if server is not None:
            server.stop()


def main() -> int:
    parser = argparse.ArgumentParser(prog="scripts/dev-relay.sh", description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", default=str(DEFAULT_DIR), help="relay state directory (default %(default)s)")
    sub = parser.add_subparsers(dest="command")

    serve = sub.add_parser("serve", help="run the relay in the foreground")
    serve.add_argument("--port", type=int, default=DEFAULT_PORT)
    serve.add_argument("--user", default=DEFAULT_USER, help="stub owner for every browser/API request")
    serve.add_argument("--bin", help="vrspi binary the relay runs as the browser's client")
    serve.add_argument("--min-version", default="0.0.0", help="minimum X-Vrspi-Version (production: 0.9.8)")
    serve.add_argument("--keep", action="store_true", help="keep the registry from the last run")

    register = sub.add_parser("register", help="register a device as the stub owner")
    register.add_argument("--name", default="dev-mac")
    register.add_argument("--install-id")

    attach = sub.add_parser("attach", help="open /attach like the browser and check a shell answers")
    attach.add_argument("--device", help="device id (default: the only online device)")
    attach.add_argument("--timeout", type=float, default=20.0)

    fake = sub.add_parser("fake-device", help="a device tunnel ending streams at a local client socket")
    fake.add_argument("--token", required=True)
    fake.add_argument("--target", required=True, help="the device's client socket")
    fake.add_argument("--version", default="0.9.8")

    e2e = sub.add_parser("e2e", help="self-contained end-to-end check")
    e2e.add_argument("--bin")
    e2e.add_argument("--user", default=DEFAULT_USER)
    e2e.add_argument("--timeout", type=float, default=20.0)

    args = parser.parse_args()
    command = args.command or "serve"
    if args.command is None:
        args = parser.parse_args(["--dir", args.dir, "serve"])
    return {
        "serve": cmd_serve,
        "register": cmd_register,
        "attach": cmd_attach,
        "fake-device": cmd_fake_device,
        "e2e": cmd_e2e,
    }[command](args)


if __name__ == "__main__":
    sys.exit(main())
