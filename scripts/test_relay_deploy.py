"""Automated validation for `relay/deploy/` (task_3 lockdown & task_12 Relay v2)."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
DEPLOY_DIR = REPO_ROOT / "relay" / "deploy"


def extract_heredoc_python(script_path: Path) -> str:
    text = script_path.read_text(encoding="utf-8")
    marker = "<<'PY'\n"
    start = text.index(marker) + len(marker)
    end = text.index("\nPY\n", start)
    return text[start:end]


def active_lines(text: str) -> str:
    return "\n".join(
        line for line in text.splitlines() if line.strip() and not line.lstrip().startswith("#")
    )


class RelayDeployTests(unittest.TestCase):
    def test_all_deploy_shell_scripts_pass_bash_syntax_check(self) -> None:
        scripts = sorted(DEPLOY_DIR.glob("*.sh"))
        self.assertGreaterEqual(len(scripts), 8)
        for script in scripts:
            result = subprocess.run(
                ["bash", "-n", str(script)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"bash -n failed for {script.name}: {result.stderr}",
            )

    def test_compose_matches_spec_v2_and_drops_ssh_mounts(self) -> None:
        compose = active_lines((DEPLOY_DIR / "docker-compose.yml").read_text(encoding="utf-8"))
        # Required v2 relay settings ([R1], Spec v2 §6)
        self.assertIn("VRSPI_RELAY_USER_HEADER: X-Forwarded-Email", compose)
        self.assertIn("VRSPI_RELAY_TUNNEL_DIR: /run/vrspi-relay/tunnels", compose)
        self.assertIn("- /opt/vrspi-relay/static:/opt/vrspi-relay/static:ro", compose)
        self.assertIn("/run/vrspi-relay:rw,noexec,nosuid,nodev", compose)
        self.assertIn("vrspi-relay-init:", compose)
        self.assertIn('chmod 0700 /var/lib/vrspi-relay', compose)

        # Legacy v1 SSH / device-dir mounts and headers must be gone
        self.assertNotIn("/run/vrspi/devices", compose)
        self.assertNotIn("VRSPI_RELAY_DEVICE_DIR", compose)
        self.assertNotIn("authorized_keys", compose)
        self.assertNotIn("X-Forwarded-Preferred-Username", compose)
        self.assertNotIn("ports:", compose)

        # oauth2-proxy v2 flags ([R1], Spec v2 §3)
        self.assertIn("--skip-jwt-bearer-tokens=true", compose)
        self.assertIn(
            "--extra-jwt-issuers=https://auth.vrspi.com/realms/vrspi=vrspi-relay",
            compose,
        )
        self.assertIn("--skip-auth-route=GET=^/api/devices/tunnel$", compose)
        self.assertIn("--proxy-websockets=true", compose)
        self.assertIn("--reverse-proxy=true", compose)
        self.assertIn("--code-challenge-method=S256", compose)

    def test_nginx_443_sets_unforgeable_ip_headers_and_ws_upgrade_on_tunnel(self) -> None:
        conf = active_lines((DEPLOY_DIR / "nginx-app-vrspi-443.conf").read_text(encoding="utf-8"))
        self.assertNotIn("$proxy_add_x_forwarded_for", conf)
        self.assertEqual(conf.count("location = /api/devices/tunnel {"), 1)
        self.assertEqual(conf.count("location / {"), 1)
        self.assertEqual(conf.count("proxy_set_header X-Real-IP $remote_addr;"), 2)
        self.assertEqual(conf.count("proxy_set_header X-Forwarded-For $remote_addr;"), 2)
        self.assertEqual(conf.count("proxy_set_header Upgrade $http_upgrade;"), 2)
        self.assertEqual(conf.count("proxy_set_header Connection $connection_upgrade;"), 2)
        self.assertEqual(conf.count('proxy_set_header X-Forwarded-Email "";'), 2)
        self.assertNotIn("proxy_set_header X-Vrspi-Device-Token", conf)
        self.assertEqual(conf.count("{"), conf.count("}"))

    def test_insert_nginx_block_inserts_replaces_and_rolls_back_on_test_failure(self) -> None:
        script = DEPLOY_DIR / "insert-nginx-block.py"
        block_v2 = DEPLOY_DIR / "nginx-app-vrspi-443.conf"
        old_v1_block = """# old header comment
# marker: vrspi-relay-443 (managed by relay/deploy)
server {
    listen 443 ssl;
    server_name app.vrspi.com;
    location / {
        proxy_pass http://vrspi-relay-auth:4180;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            nginx_conf = tmp_path / "nginx.conf"
            base = (
                "events {}\nhttp {\n"
                "    server {\n        listen 80;\n        server_name example.com;\n    }\n"
                "}\n"
            )
            nginx_conf.write_text(base, encoding="utf-8")

            env = dict(os.environ, NGINX_CONF=str(nginx_conf), SKIP_NGINX_TEST="1")

            # 1. Insert old v1 block first
            v1_file = tmp_path / "v1.conf"
            v1_file.write_text(old_v1_block, encoding="utf-8")
            res = subprocess.run(
                ["python3", str(script), str(v1_file), "vrspi-relay-443"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            after_v1 = nginx_conf.read_text(encoding="utf-8")
            self.assertIn("$proxy_add_x_forwarded_for", after_v1)

            # 2. Without --replace, existing marker is a no-op
            res_noop = subprocess.run(
                ["python3", str(script), str(block_v2), "vrspi-relay-443"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_noop.returncode, 0)
            self.assertIn("$proxy_add_x_forwarded_for", nginx_conf.read_text(encoding="utf-8"))

            # 3. With --replace, upgrades cleanly to v2 block and preserves neighbour blocks
            res_rep = subprocess.run(
                ["python3", str(script), "--replace", str(block_v2), "vrspi-relay-443"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_rep.returncode, 0, res_rep.stderr)
            after_v2 = nginx_conf.read_text(encoding="utf-8")
            self.assertNotIn("$proxy_add_x_forwarded_for", after_v2)
            self.assertNotIn("# old header comment", after_v2)
            self.assertEqual(after_v2.count("server_name app.vrspi.com;"), 1)
            self.assertIn("location = /api/devices/tunnel {", after_v2)
            self.assertIn("server_name example.com;", after_v2)
            self.assertEqual(after_v2.count("{"), after_v2.count("}"))

            # 4. Second --replace is an idempotent no-op (no new backup created)
            backups_before = sorted(tmp_path.glob("nginx.conf.bak-*"))
            res_idem = subprocess.run(
                ["python3", str(script), "--replace", str(block_v2), "vrspi-relay-443"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_idem.returncode, 0)
            self.assertEqual(sorted(tmp_path.glob("nginx.conf.bak-*")), backups_before)

            # 5. Simulated `docker exec ... nginx -t` failure restores original file
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            fake_docker = fake_bin / "docker"
            fake_docker.write_text("#!/bin/sh\necho 'emerg: bad upstream' >&2\nexit 1\n", encoding="utf-8")
            fake_docker.chmod(0o755)

            nginx_conf.write_text(after_v1, encoding="utf-8")
            fail_env = dict(
                os.environ,
                NGINX_CONF=str(nginx_conf),
                PATH=f"{fake_bin}:{os.environ.get('PATH', '')}",
            )
            fail_env.pop("SKIP_NGINX_TEST", None)
            res_fail = subprocess.run(
                ["python3", str(script), "--replace", str(block_v2), "vrspi-relay-443"],
                env=fail_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(res_fail.returncode, 0)
            self.assertEqual(nginx_conf.read_text(encoding="utf-8"), after_v1)

    @unittest.skipUnless(Path("/usr/sbin/sshd").is_file(), "/usr/sbin/sshd required")
    def test_sshd_lockdown_and_v2_removal_validate_under_real_sshd(self) -> None:
        lockdown_py = extract_heredoc_python(DEPLOY_DIR / "lockdown-ssh.sh")
        remove_py = extract_heredoc_python(DEPLOY_DIR / "install-host.sh")

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            hostkey = tmp_path / "ssh_host_ed25519_key"
            subprocess.run(
                ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(hostkey)],
                check=True,
            )
            lockdown_script = tmp_path / "lockdown.py"
            lockdown_script.write_text(lockdown_py, encoding="utf-8")
            remove_script = tmp_path / "remove.py"
            remove_script.write_text(remove_py, encoding="utf-8")

            sshd_cfg = tmp_path / "sshd_config"
            base_cfg = f"Port 2222\nHostKey {hostkey}\nAcceptEnv LANG LC_*\n"
            live_v1_cfg = (
                base_cfg
                + "\n# --- vrspi relay device tunnels ---\n"
                + "Match User vrspi-tunnel\n"
                + "    AllowTcpForwarding remote\n"
                + "    PermitOpen none\n"
                + "    PermitTTY no\n"
                + "    StreamLocalBindUnlink yes\n"
            )
            sshd_cfg.write_text(live_v1_cfg, encoding="utf-8")

            # Step A: task_3 lockdown upgrades v1 block and enforces AllowStreamLocalForwarding remote
            subprocess.run(
                [
                    "python3",
                    str(lockdown_script),
                    str(sshd_cfg),
                    "vrspi-tunnel",
                    "/etc/ssh/vrspi-tunnel/authorized_keys",
                    "/usr/sbin/sshd",
                ],
                check=True,
            )
            eff = subprocess.check_output(
                [
                    "/usr/sbin/sshd",
                    "-T",
                    "-f",
                    str(sshd_cfg),
                    "-C",
                    "user=vrspi-tunnel,host=app.vrspi.com,addr=1.2.3.4",
                ],
                text=True,
            )
            eff_lines = set(line.strip() for line in eff.splitlines())
            self.assertIn("allowtcpforwarding remote", eff_lines)
            self.assertIn("allowstreamlocalforwarding remote", eff_lines)
            self.assertIn("authorizedkeysfile /etc/ssh/vrspi-tunnel/authorized_keys", eff_lines)

            # Step B: task_12 Relay v2 removes the Match block completely and passes sshd -t
            subprocess.run(
                ["python3", str(remove_script), str(sshd_cfg), "vrspi-tunnel", "/usr/sbin/sshd"],
                check=True,
            )
            cleaned = sshd_cfg.read_text(encoding="utf-8")
            self.assertNotIn("vrspi-tunnel", cleaned)
            self.assertNotIn("vrspi relay device tunnels", cleaned)
            subprocess.run(["/usr/sbin/sshd", "-t", "-f", str(sshd_cfg)], check=True)

            # Step C: removing directly from an un-locked-down v1 sshd_config also works cleanly
            sshd_cfg.write_text(live_v1_cfg, encoding="utf-8")
            subprocess.run(
                ["python3", str(remove_script), str(sshd_cfg), "vrspi-tunnel", "/usr/sbin/sshd"],
                check=True,
            )
            self.assertNotIn("vrspi-tunnel", sshd_cfg.read_text(encoding="utf-8"))

    def test_keycloak_audience_mapper_script_apply_status_drift_and_remove(self) -> None:
        script = DEPLOY_DIR / "configure-keycloak-audience.sh"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            state_file = tmp_path / "mappers.json"
            state_file.write_text("[]", encoding="utf-8")
            cleaned_cfgs = tmp_path / "cleaned.log"
            auth_env = tmp_path / "keycloak.env"
            auth_env.write_text("ADMIN_USER=vrspi-admin\nADMIN_PASSWORD=test-secret\n", encoding="utf-8")

            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            # Mock `id` so `[ "$(id -u)" = 0 ]` passes without sudo, and mock `docker` for kcadm.sh
            fake_id = fake_bin / "id"
            fake_id.write_text("#!/bin/sh\necho 0\n", encoding="utf-8")
            fake_id.chmod(stat.S_IRWXU)

            fake_docker = fake_bin / "docker"
            fake_docker.write_text(
                f"""#!/usr/bin/env python3
import json, pathlib, sys

state = pathlib.Path({str(state_file)!r})
cleaned = pathlib.Path({str(cleaned_cfgs)!r})
args = sys.argv[1:]
if args and args[0] == "exec":
    args = args[1:]
if args and args[0] == "-i":
    args = args[1:]
container = args[0]
cmd = args[1:]

if cmd[0] == "rm":
    cleaned.write_text(cmd[-1], encoding="utf-8")
    raise SystemExit(0)

# kcadm invocation
sub = cmd[1]
if sub == "config":
    raise SystemExit(0)
if sub == "get" and cmd[2] == "clients":
    print("8e71eaf1-0efa-4437-8a00-cd9a68cb6d10")
    raise SystemExit(0)
if sub == "get" and "protocol-mappers/models" in cmd[2]:
    print(state.read_text(encoding="utf-8"))
    raise SystemExit(0)
if sub == "create":
    doc = json.load(sys.stdin)
    doc["id"] = "mapper-123"
    mappers = json.loads(state.read_text(encoding="utf-8"))
    mappers.append(doc)
    state.write_text(json.dumps(mappers), encoding="utf-8")
    raise SystemExit(0)
if sub == "update":
    doc = json.load(sys.stdin)
    mappers = [doc if m.get("id") == doc.get("id") else m for m in json.loads(state.read_text(encoding="utf-8"))]
    state.write_text(json.dumps(mappers), encoding="utf-8")
    raise SystemExit(0)
if sub == "delete":
    target_id = cmd[2].rsplit("/", 1)[-1]
    mappers = [m for m in json.loads(state.read_text(encoding="utf-8")) if m.get("id") != target_id]
    state.write_text(json.dumps(mappers), encoding="utf-8")
    raise SystemExit(0)
raise SystemExit(f"unexpected mock docker call: {{cmd}}")
""",
                encoding="utf-8",
            )
            fake_docker.chmod(stat.S_IRWXU)

            env = dict(
                os.environ,
                VRSPI_KEYCLOAK_ENV=str(auth_env),
                PATH=f"{fake_bin}:{os.environ.get('PATH', '')}",
            )

            # 1. --status exits 1 when mapper is absent
            r_absent = subprocess.run(["bash", str(script), "--status"], env=env, capture_output=True, text=True)
            self.assertEqual(r_absent.returncode, 1)
            self.assertTrue(cleaned_cfgs.exists(), "temporary kcadm config must be deleted on exit")

            # 2. --apply creates the exact vrspi-relay audience mapper without leaking secrets
            r_create = subprocess.run(["bash", str(script), "--apply"], env=env, capture_output=True, text=True)
            self.assertEqual(r_create.returncode, 0, r_create.stderr)
            self.assertNotIn("test-secret", r_create.stdout + r_create.stderr)
            mappers = json.loads(state_file.read_text(encoding="utf-8"))
            self.assertEqual(len(mappers), 1)
            self.assertEqual(mappers[0]["protocolMapper"], "oidc-audience-mapper")
            self.assertEqual(mappers[0]["config"]["included.client.audience"], "vrspi-relay")
            self.assertEqual(mappers[0]["config"]["access.token.claim"], "true")
            self.assertEqual(mappers[0]["config"]["id.token.claim"], "false")

            # 3. --status exits 0 now, and second --apply is idempotent
            r_present = subprocess.run(["bash", str(script), "--status"], env=env, capture_output=True, text=True)
            self.assertEqual(r_present.returncode, 0)
            r_idem = subprocess.run(["bash", str(script), "--apply"], env=env, capture_output=True, text=True)
            self.assertEqual(r_idem.returncode, 0)
            self.assertIn("already configured", r_idem.stdout)

            # 4. Drift in config is healed via update
            mappers[0]["config"]["access.token.claim"] = "false"
            state_file.write_text(json.dumps(mappers), encoding="utf-8")
            self.assertEqual(
                subprocess.run(["bash", str(script), "--status"], env=env, capture_output=True).returncode,
                1,
            )
            r_heal = subprocess.run(["bash", str(script), "--apply"], env=env, capture_output=True, text=True)
            self.assertEqual(r_heal.returncode, 0)
            self.assertIn("updated", r_heal.stdout)
            self.assertEqual(
                json.loads(state_file.read_text(encoding="utf-8"))[0]["config"]["access.token.claim"],
                "true",
            )

            # 5. --remove deletes mapper cleanly (used by rollback-v2.sh)
            r_rm = subprocess.run(["bash", str(script), "--remove"], env=env, capture_output=True, text=True)
            self.assertEqual(r_rm.returncode, 0)
            self.assertEqual(json.loads(state_file.read_text(encoding="utf-8")), [])

    @unittest.skipUnless(Path("/usr/sbin/sshd").is_file(), "/usr/sbin/sshd required")
    def test_rollback_v2_restores_snapshot_files_and_sshd_cleanly(self) -> None:
        rollback_script = DEPLOY_DIR / "rollback-v2.sh"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            hostkey = tmp_path / "ssh_host_ed25519_key"
            subprocess.run(
                ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(hostkey)],
                check=True,
            )

            install_dir = tmp_path / "opt-relay"
            (install_dir / "static").mkdir(parents=True)
            (install_dir / "vrspi_relay.py").write_text("# v2\n", encoding="utf-8")
            (install_dir / "docker-compose.yml").write_text("# v2 compose\n", encoding="utf-8")

            nginx_conf = tmp_path / "nginx.conf"
            nginx_conf.write_text("events {}\nhttp { # v2 }\n", encoding="utf-8")
            sshd_conf = tmp_path / "sshd_config"
            sshd_conf.write_text(f"Port 2222\nHostKey {hostkey}\n", encoding="utf-8")

            snap = tmp_path / "backups" / "v2-2026-11-29"
            (snap / "opt-vrspi-relay").mkdir(parents=True)
            (snap / "opt-vrspi-relay" / "vrspi_relay.py").write_text("# v1 original\n", encoding="utf-8")
            (snap / "nginx.conf").write_text("events {}\nhttp { # v1 original }\n", encoding="utf-8")
            v1_sshd = (
                f"Port 2222\nHostKey {hostkey}\n"
                "# --- vrspi relay device tunnels ---\n"
                "Match User root\n    AllowTcpForwarding remote\n"
            )
            (snap / "sshd_config").write_text(v1_sshd, encoding="utf-8")
            (snap / "mapper_existed").write_text("1\n", encoding="utf-8")
            (tmp_path / "backups" / "v2-latest").symlink_to(snap)

            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            for name, body in (
                ("id", "#!/bin/sh\necho 0\n"),
                ("docker", "#!/bin/sh\nexit 0\n"),
            ):
                p = fake_bin / name
                p.write_text(body, encoding="utf-8")
                p.chmod(stat.S_IRWXU)

            env = dict(
                os.environ,
                VRSPI_BACKUP_ROOT=str(tmp_path / "backups"),
                VRSPI_RELAY_INSTALL_DIR=str(install_dir),
                NGINX_CONF=str(nginx_conf),
                VRSPI_SSHD_CONFIG=str(sshd_conf),
                VRSPI_SSHD_BIN="/usr/sbin/sshd",
                VRSPI_SKIP_SYSTEMCTL="1",
                SKIP_NGINX_TEST="1",
                PATH=f"{fake_bin}:{os.environ.get('PATH', '')}",
            )

            res = subprocess.run(
                ["bash", str(rollback_script)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual((install_dir / "vrspi_relay.py").read_text(encoding="utf-8"), "# v1 original\n")
            self.assertFalse((install_dir / "static").exists())
            self.assertEqual(nginx_conf.read_text(encoding="utf-8"), "events {}\nhttp { # v1 original }\n")
            self.assertEqual(sshd_conf.read_text(encoding="utf-8"), v1_sshd)


if __name__ == "__main__":
    unittest.main()
