"""Who may reach which machine through the relay.

Ownership comes only from the registry: the browser side from the signed-in
user, the device side from its token. Socket filenames, identity headers on
the tunnel route, and other users' device ids must never grant access.
"""

import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from relay_test_support import OTHER, OWNER, RelayCase, install_id


class RelayOwnership(RelayCase):
    def test_attach_resolves_only_the_owners_online_device(self):
        _, mine = self.register()
        device_id = mine["device_id"]
        self.assertIsNone(self.relay.device_socket(OWNER, device_id))  # offline
        self.online(mine["device_token"])
        self.assertEqual(
            self.relay.device_socket(OWNER, device_id),
            self.root / "t" / f"{device_id}.sock",
        )
        self.assertIsNone(self.relay.device_socket(OTHER, device_id))

    def test_a_socket_nobody_registered_is_nobodys_device(self):
        planted = self.root / "t" / ("e" * 32 + ".sock")
        planted.touch()
        self.assertIsNone(self.relay.device_socket(OWNER, "e" * 32))
        for name in (f"{OWNER}@mac", "../t/" + "e" * 32, "", "E" * 32):
            self.assertIsNone(self.relay.device_socket(OWNER, name), name)

    def test_tunnel_route_ignores_identity_headers(self):
        _, mine = self.register(user=OWNER)
        # The proxy skips this route, so a client can send any identity
        # header. Without a token it is still nobody.
        spoofed = {
            "X-Forwarded-Email": OTHER,
            "X-Forwarded-User": OTHER,
            "X-Forwarded-Preferred-Username": OTHER,
        }
        self.assertEqual(self.device(None, extra_headers=spoofed).status, 401)
        # With a token, the owner is the token's, whatever the headers say.
        self.online(mine["device_token"], extra_headers=spoofed)
        self.assertTrue(self.devices(OWNER)[0]["connected"])
        self.assertEqual(self.devices(OTHER), [])
        self.assertIsNone(self.relay.device_socket(OTHER, mine["device_id"]))

    def test_one_owners_token_cannot_reach_another_owners_device(self):
        machine = install_id()
        _, mine = self.register(user=OWNER, install=machine)
        _, theirs = self.register(user=OTHER, install=machine)
        self.online(theirs["device_token"])
        # Their tunnel is up; mine is not, and my list shows only mine.
        self.assertEqual([d["connected"] for d in self.devices(OWNER)], [False])
        self.assertIsNone(self.relay.device_socket(OWNER, theirs["device_id"]))
        self.assertIsNone(self.relay.device_socket(OWNER, mine["device_id"]))

    def test_tunnel_socket_directory_is_private(self):
        _, mine = self.register()
        self.online(mine["device_token"])
        self.assertEqual((self.root / "t").stat().st_mode & 0o777, 0o700)


if __name__ == "__main__":
    unittest.main()
