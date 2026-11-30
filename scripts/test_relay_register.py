"""Device registration on the relay (spec v2 section 2).

A device is (owner, install_id). Registering issues a device token that is
shown once and stored only as a hash; registering again rotates it. These
drive the real request handler over HTTP, with the signed-in user in the
header oauth2-proxy sets.
"""

import json
import re
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from relay_test_support import OTHER, OURS, OWNER, RelayCase, install_id


class RelayRegistration(RelayCase):
    def entries(self):
        return json.loads(self.registry.read_text())

    def test_register_issues_a_token_stored_only_as_a_hash(self):
        status, body = self.register(name="MacBook-Pro-2")
        self.assertEqual(status, 200, body)
        self.assertRegex(body["device_id"], r"^[0-9a-f]{32}$")
        self.assertRegex(body["device_token"], r"^vdt_[A-Za-z0-9_-]{43}$")
        self.assertEqual(body["tunnel_url"], "wss://app.vrspi.com/api/devices/tunnel")
        raw = self.registry.read_text()
        self.assertNotIn(body["device_token"], raw)
        self.assertNotIn(body["device_token"][4:], raw)
        entry = self.entries()[body["device_id"]]
        self.assertEqual(entry["owner"], OWNER)
        self.assertEqual(entry["name"], "MacBook-Pro-2")
        self.assertRegex(entry["token_hash"], r"^[0-9a-f]{64}$")
        self.assertEqual(self.registry.stat().st_mode & 0o777, 0o600)

    def test_same_install_id_keeps_the_device_and_rotates_the_token(self):
        machine = install_id()
        _, first = self.register(name="mac", install=machine)
        _, second = self.register(name="mac-renamed", install=machine)
        self.assertEqual(first["device_id"], second["device_id"])
        self.assertNotEqual(first["device_token"], second["device_token"])
        self.assertEqual(len(self.entries()), 1)
        self.assertEqual(self.devices()[0]["name"], "mac-renamed")
        self.assertEqual(self.device(first["device_token"]).status, 401)
        self.assertEqual(self.device(second["device_token"]).status, 101)

    def test_same_install_id_under_two_owners_is_two_devices(self):
        # [R4] No 409, and nothing that tells one account about another's.
        machine = install_id()
        status, mine = self.register(user=OWNER, install=machine)
        self.assertEqual(status, 200)
        status, theirs = self.register(user=OTHER, install=machine)
        self.assertEqual(status, 200, theirs)
        self.assertNotEqual(mine["device_id"], theirs["device_id"])
        self.assertEqual([d["id"] for d in self.devices(OWNER)], [mine["device_id"]])
        self.assertEqual([d["id"] for d in self.devices(OTHER)], [theirs["device_id"]])

    def test_owner_header_is_normalized(self):
        status, body = self.register(user="  VRSPI33@Gmail.com ")
        self.assertEqual(status, 200)
        self.assertEqual(self.entries()[body["device_id"]]["owner"], OWNER)

    def test_eleventh_device_is_refused(self):
        for index in range(10):
            status, _ = self.register(name=f"m{index}")
            self.assertEqual(status, 200)
        status, body = self.register(name="m10")
        self.assertEqual(status, 409)
        self.assertIn("error", body)
        self.assertEqual(len(self.entries()), 10)

    def test_bad_requests_write_nothing(self):
        cases = [
            {"name": "mac"},
            {"name": "mac", "install_id": "ABC"},
            {"name": "mac", "install_id": "g" * 32},
            {"name": "../mac", "install_id": install_id()},
            {"name": "", "install_id": install_id()},
            ["not", "an", "object"],
        ]
        for body in cases:
            status, _ = self.request("POST", "/api/devices/register", body)
            self.assertEqual(status, 400, body)
        status, _ = self.request(
            "POST", "/api/devices/register", raw=b"x" * 9000,
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(status, 413)
        status, _ = self.request(
            "POST", "/api/devices/register", raw=b'{"name":"mac"}',
            headers={"Content-Type": "text/plain"},
        )
        self.assertEqual(status, 415)
        self.assertFalse(self.registry.exists())

    def test_legacy_public_key_is_accepted_and_ignored(self):
        status, body = self.request(
            "POST", "/api/devices/register",
            {"name": "mac", "install_id": install_id(), "public_key": "ssh-ed25519 AAAA"},
        )
        self.assertEqual(status, 200, body)
        self.assertNotIn("public_key", self.entries()[body["device_id"]])

    def test_unauthenticated_and_cross_site_requests_are_refused(self):
        status, _ = self.register(user=None)
        self.assertEqual(status, 401)
        status, _ = self.register(headers={"Origin": "https://evil.example"})
        self.assertEqual(status, 403)
        status, _ = self.register(headers={"Sec-Fetch-Site": "cross-site"})
        self.assertEqual(status, 403)
        self.assertFalse(self.registry.exists())
        status, _ = self.register(headers={"Origin": OURS})
        self.assertEqual(status, 200)

    def test_remove_is_owner_only_and_does_not_confirm_ids(self):
        _, mine = self.register()
        status, _ = self.request("DELETE", f"/api/devices/{mine['device_id']}", user=OTHER)
        self.assertEqual(status, 404)
        status, _ = self.request("DELETE", "/api/devices/" + "a" * 32)
        self.assertEqual(status, 404)
        status, _ = self.request("DELETE", "/api/devices/../devices.json")
        self.assertEqual(status, 404)
        status, body = self.request("DELETE", f"/api/devices/{mine['device_id']}")
        self.assertEqual(status, 200, body)
        self.assertEqual(self.entries(), {})
        self.assertEqual(self.device(mine["device_token"]).status, 401)

    def test_corrupt_registry_is_never_overwritten(self):
        self.registry.write_text("{not json")
        status, _ = self.register()
        self.assertEqual(status, 500)
        self.assertEqual(self.registry.read_text(), "{not json")

    def test_registration_can_be_closed(self):
        self.relay.REGISTRATION_OPEN = False
        status, body = self.register()
        self.assertEqual(status, 503, body)
        self.assertFalse(self.registry.exists())

    def test_list_shows_online_only_with_a_live_tunnel(self):
        _, mine = self.register(name="mac")
        self.assertEqual(self.devices(), [
            {"id": mine["device_id"], "name": "mac", "connected": False, "removable": True}
        ])
        self.online(mine["device_token"])
        self.assertTrue(self.devices()[0]["connected"])
        self.assertTrue(re.fullmatch(r"[0-9a-f]{32}", self.devices()[0]["id"]))


if __name__ == "__main__":
    unittest.main()
