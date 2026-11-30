"""The device tunnel (spec v2 sections 3 to 6), driven by a fake device over a
real socket: every HTTP refusal and close code, flow control, stream limits,
the OPEN deadline, and the rule that a displaced tunnel never removes its
successor's socket.
"""

import pathlib
import socket
import struct
import sys
import threading
import time
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from relay_test_support import (  # noqa: E402
    CLOSE, DATA, OPEN, OPEN_FAIL, OPEN_OK, OWNER, WINDOW, RelayCase,
)
from test_relay_usage import Browser, EchoBridge  # noqa: E402


def u32(value):
    return struct.pack(">I", value)


class TunnelHandshake(RelayCase):
    def token(self):
        _, body = self.register()
        return body["device_id"], body["device_token"]

    def test_good_token_upgrades_with_the_subprotocol(self):
        _, token = self.token()
        device = self.online(token)
        self.assertEqual(device.headers["sec-websocket-protocol"], "vrspi-tunnel.1")

    def test_bad_or_unknown_tokens_get_401(self):
        self.token()
        for token in (None, "vdt_short", "vdt_" + "A" * 43, "x" * 47):
            device = self.device(token)
            self.assertEqual(device.status, 401, token)

    def test_a_browser_cannot_open_a_tunnel(self):
        _, token = self.token()
        device = self.device(token, extra_headers={"Origin": "https://app.vrspi.com"})
        self.assertEqual(device.status, 403)

    def test_subprotocol_and_version_are_checked(self):
        _, token = self.token()
        self.assertEqual(self.device(token, subprotocol=None).status, 400)
        self.assertEqual(self.device(token, subprotocol="other.1").status, 400)
        old = self.device(token, version="0.9.7")
        self.assertEqual(old.status, 426)
        self.assertEqual(old.body, {"error": "update Vrspi"})
        self.assertEqual(self.device(token, version=None).status, 426)
        self.assertEqual(self.device(token, version="1.0.0-beta").status, 101)

    def test_bearer_token_only_on_direct_loopback(self):
        _, token = self.token()
        direct = self.device(token, token_header="Authorization")
        self.assertEqual(direct.status, 101)
        direct.close()
        # Through nginx (X-Real-IP set), a bearer belongs to oauth2-proxy.
        proxied = self.device(token, token_header="Authorization",
                              extra_headers={"X-Real-IP": "203.0.113.9"})
        self.assertEqual(proxied.status, 401)

    def test_failures_are_rate_limited_per_real_ip(self):
        _, token = self.token()
        attacker = {"X-Real-IP": "203.0.113.66"}
        for _ in range(10):
            self.assertEqual(self.device("vdt_" + "B" * 43, extra_headers=attacker).status, 401)
        self.assertEqual(self.device("vdt_" + "B" * 43, extra_headers=attacker).status, 429)
        # Even a good token from that address waits out the block...
        self.assertEqual(self.device(token, extra_headers=attacker).status, 429)
        # ...but another address, all behind the same proxy, is unaffected.
        good = self.device(token, extra_headers={"X-Real-IP": "198.51.100.7"})
        self.assertEqual(good.status, 101)

    def test_rate_limit_table_is_bounded(self):
        limiter = self.relay.FailureLimiter()
        for index in range(5000):
            limiter.fail(f"10.0.{index // 256}.{index % 256}")
        self.assertLessEqual(len(limiter.table), 4096)

    def test_capacity_limit_answers_503(self):
        self.relay.MAX_TUNNELS = 1
        _, first = self.token()
        _, second = self.token()
        self.online(first)
        self.assertEqual(self.device(second).status, 503)

    def test_newest_tunnel_wins_and_keeps_its_socket(self):
        device_id, token = self.token()
        old = self.online(token)
        new = self.online(token)
        self.assertEqual(old.close_code(), 4409)
        # [R5] The displaced tunnel's teardown must not unlink the new socket.
        time.sleep(0.2)
        path = self.root / "t" / f"{device_id}.sock"
        self.assertTrue(path.exists())
        client = self.local_client(device_id)
        stream_id, _ = new.expect(OPEN)
        self.assertEqual(stream_id, 1)
        client.close()

    def test_delete_closes_the_tunnel_with_4401(self):
        device_id, token = self.token()
        device = self.online(token)
        status, _ = self.request("DELETE", f"/api/devices/{device_id}")
        self.assertEqual(status, 200)
        self.assertEqual(device.close_code(), 4401)
        self.assertFalse((self.root / "t" / f"{device_id}.sock").exists())

    def test_rotating_the_token_closes_the_old_tunnel_with_4401(self):
        _, body = self.register(install="c" * 32)
        device = self.online(body["device_token"])
        self.register(install="c" * 32)
        self.assertEqual(device.close_code(), 4401)

    def test_text_and_oversized_frames_close_the_tunnel(self):
        _, token = self.token()
        device = self.online(token)
        device.send_frame(b"hello", opcode=0x1)
        self.assertEqual(device.close_code(), 4400)
        device = self.online(token)
        device.send_frame(b"x" * 70000)
        self.assertEqual(device.close_code(), 4413)

    def test_unknown_message_type_is_a_protocol_error(self):
        _, token = self.token()
        device = self.online(token)
        device.send(9, 1)
        self.assertEqual(device.close_code(), 4400)

    def test_idle_tunnel_is_closed(self):
        self.relay.IDLE_TIMEOUT = 0.5
        _, token = self.token()
        device = self.online(token)
        self.assertEqual(device.close_code(timeout=5), 1001)

    def test_ping_is_answered_and_keeps_the_tunnel(self):
        self.relay.IDLE_TIMEOUT = 1.0
        _, token = self.token()
        device = self.online(token)
        for _ in range(3):
            device.send_frame(b"hb", opcode=0x9)
            opcode, payload = device.read_frame()
            self.assertEqual((opcode, payload), (0xA, b"hb"))
            time.sleep(0.5)
        self.assertTrue(self.devices()[0]["connected"])


class TunnelStreams(RelayCase):
    def setUp(self):
        super().setUp()
        _, body = self.register()
        self.device_id = body["device_id"]
        self.dev = self.online(body["device_token"])

    def open_stream(self):
        client = self.local_client(self.device_id)
        stream_id, payload = self.dev.expect(OPEN)
        self.assertEqual(payload, b"")
        self.dev.send(OPEN_OK, stream_id)
        return client, stream_id

    def test_bytes_flow_both_ways_with_window_after_write(self):
        client, sid = self.open_stream()
        client.sendall(b"from the browser")
        got_sid, payload = self.dev.expect(DATA)
        self.assertEqual((got_sid, payload), (sid, b"from the browser"))
        self.dev.send(DATA, sid, b"from the device")
        self.assertEqual(client.recv(100), b"from the device")
        got_sid, payload = self.dev.expect(WINDOW)
        self.assertEqual((got_sid, payload), (sid, u32(15)))

    def test_relay_respects_the_devices_credit(self):
        client, sid = self.open_stream()
        # From a thread: once the credit is spent the relay stops reading, so
        # the rest of this write waits, which is the point.
        def write():
            try:
                client.sendall(b"z" * (300 * 1024))
            except OSError:
                pass  # still blocked when the test ends: that is the backpressure

        threading.Thread(target=write, daemon=True).start()
        received = 0
        while received < 256 * 1024:
            got_sid, payload = self.dev.expect(DATA)
            self.assertLessEqual(len(payload) + 5, 65536)  # fits a 64 KiB frame
            received += len(payload)
        self.assertEqual(received, 256 * 1024)
        # Out of credit: nothing more until a WINDOW.
        with self.assertRaises(socket.timeout):
            self.dev.read_frame(timeout=0.5)
        self.dev.send(WINDOW, sid, u32(4096))
        _, payload = self.dev.expect(DATA)
        self.assertEqual(len(payload), 4096)

    def test_device_exceeding_credit_gets_close_3(self):
        # The local client never reads, so no credit comes back: the fifth
        # full DATA message is past the 256 KiB window.
        _, sid = self.open_stream()
        for _ in range(5):
            self.dev.send(DATA, sid, b"y" * 65536)
        while True:
            event = self.dev.next(timeout=5)
            self.assertEqual(event[0], "msg", event)
            if event[1] == CLOSE:
                self.assertEqual((event[2], event[3]), (sid, bytes([3])))
                break
            self.assertEqual(event[1], WINDOW)  # only for bytes already written

    def test_window_zero_or_overflow_is_a_flow_violation(self):
        _, sid = self.open_stream()
        self.dev.send(WINDOW, sid, u32(0))
        got_sid, payload = self.dev.expect(CLOSE)
        self.assertEqual((got_sid, payload), (sid, bytes([3])))
        _, sid = self.open_stream()
        self.dev.send(WINDOW, sid, u32(1))  # credit is already 256 KiB
        got_sid, payload = self.dev.expect(CLOSE)
        self.assertEqual((got_sid, payload), (sid, bytes([3])))

    def test_unknown_stream_gets_close_2_and_the_tunnel_stays(self):
        self.dev.send(DATA, 77, b"stray")
        got_sid, payload = self.dev.expect(CLOSE)
        self.assertEqual((got_sid, payload), (77, bytes([2])))
        client, sid = self.open_stream()
        client.sendall(b"still up")
        self.assertEqual(self.dev.expect(DATA), (sid, b"still up"))

    def test_open_fail_closes_the_local_connection(self):
        client = self.local_client(self.device_id)
        sid, _ = self.dev.expect(OPEN)
        self.dev.send(OPEN_FAIL, sid, bytes([1]))
        self.assertEqual(client.recv(10), b"")

    def test_open_deadline_closes_an_unanswered_stream(self):
        self.relay.OPEN_DEADLINE = 0.4
        client = self.local_client(self.device_id)
        sid, _ = self.dev.expect(OPEN)
        got_sid, payload = self.dev.expect(CLOSE, timeout=3)
        self.assertEqual((got_sid, payload), (sid, bytes([0])))
        self.assertEqual(client.recv(10), b"")
        # A late OPEN_OK for it is ignored; the tunnel stays up.
        self.dev.send(OPEN_OK, sid)
        self.assertTrue(self.devices()[0]["connected"])

    def test_stream_ids_increase_and_are_never_reused(self):
        seen = []
        for _ in range(3):
            client, sid = self.open_stream()
            seen.append(sid)
            client.close()
            got_sid, payload = self.dev.expect(CLOSE)
            self.assertEqual((got_sid, payload), (sid, bytes([1])))
        self.assertEqual(seen, [1, 2, 3])

    def test_at_most_eight_streams(self):
        clients = [self.open_stream()[0] for _ in range(8)]
        extra = self.local_client(self.device_id)
        self.assertEqual(extra.recv(10), b"")
        with self.assertRaises(socket.timeout):
            self.dev.read_frame(timeout=0.5)
        clients[0].close()
        self.dev.expect(CLOSE)
        # The refused ninth connection never got an id.
        _, sid = self.open_stream()
        self.assertEqual(sid, 9)

    def test_device_close_ends_the_local_connection(self):
        client, sid = self.open_stream()
        self.dev.send(CLOSE, sid, bytes([1]))
        self.assertEqual(client.recv(10), b"")

    def test_tunnel_loss_ends_every_stream_and_the_socket(self):
        client, _ = self.open_stream()
        self.dev.close()
        self.assertEqual(client.recv(10), b"")
        deadline = time.monotonic() + 3
        path = self.root / "t" / f"{self.device_id}.sock"
        while path.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertFalse(path.exists())
        self.assertFalse(self.devices()[0]["connected"])


class BrowserSessionEnd(RelayCase):
    """When the machine side of a browser session ends, the browser hears it.

    Before the fix the relay's read loop sat in ws_read with no timeout, so
    the tab kept showing Connected with a dead terminal until a key press.
    """

    def setUp(self):
        super().setUp()
        self.addCleanup(setattr, self.relay, "Bridge", self.relay.Bridge)
        self.relay.Bridge = EchoBridge

    def next_frame(self, browser, timeout=5.0):
        browser.sock.settimeout(timeout)
        while len(browser.buffer) < 2:
            chunk = browser.sock.recv(65536)
            if not chunk:
                return None
            browser.buffer += chunk
        opcode, length, offset = browser.buffer[0] & 0x0F, browser.buffer[1] & 0x7F, 2
        if length == 126:
            while len(browser.buffer) < 4:
                browser.buffer += browser.sock.recv(65536)
            length, offset = struct.unpack(">H", browser.buffer[2:4])[0], 4
        while len(browser.buffer) < offset + length:
            browser.buffer += browser.sock.recv(65536)
        payload = browser.buffer[offset:offset + length]
        browser.buffer = browser.buffer[offset + length:]
        return opcode, payload

    def test_device_side_ending_closes_the_browser_with_1000(self):
        _, mine = self.register()
        self.online(mine["device_token"])
        browser = Browser(self.port, mine["device_id"])
        self.addCleanup(browser.sock.close)
        self.assertEqual(browser.status, 101)
        browser.send(b"hello")
        self.assertIn(b"hello", browser.read_until(b"hello"))
        # The machine goes away: the client in the PTY sees EOF and exits.
        EchoBridge.instances[-1].far.close()
        frame = self.next_frame(browser)
        while frame is not None and frame[0] != 0x8:
            frame = self.next_frame(browser)
        self.assertIsNotNone(frame, "socket ended without a close frame")
        code = struct.unpack(">H", frame[1][:2])[0]
        self.assertEqual((code, frame[1][2:]), (1000, b"device closed"))
        # ...and the relay hangs up rather than waiting for a key press.
        browser.sock.settimeout(5)
        self.assertEqual(browser.sock.recv(65536), b"")
        deadline = time.monotonic() + 3
        while self.relay.BROWSER_SESSIONS and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertEqual(self.relay.BROWSER_SESSIONS, {})


class TunnelLogging(RelayCase):
    def test_tokens_and_data_are_never_logged(self):
        lines = []
        original = self.relay.log
        self.relay.log = lines.append
        self.addCleanup(setattr, self.relay, "log", original)
        _, body = self.register()
        device = self.online(body["device_token"])
        client = self.local_client(body["device_id"])
        sid, _ = device.expect(OPEN)
        device.send(OPEN_OK, sid)
        client.sendall(b"secret-keystrokes")
        device.expect(DATA)
        device.send(DATA, sid, b"secret-screen")
        client.recv(100)
        client.close()
        device.expect(WINDOW)
        device.expect(CLOSE)
        self.request("DELETE", f"/api/devices/{body['device_id']}")
        device.close_code()
        text = "\n".join(lines)
        self.assertIn(body["device_id"], text)
        for secret in (body["device_token"], body["device_token"][4:], "secret-keystrokes", "secret-screen"):
            self.assertNotIn(secret, text)


if __name__ == "__main__":
    unittest.main()
