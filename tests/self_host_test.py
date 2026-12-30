#!/usr/bin/env python3
"""Static checks for the free Harksome Self Host package."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SELF_HOST = ROOT / "deploy" / "self-host"
COMPOSE = SELF_HOST / "compose.yaml"
DOCS = ROOT / "docs" / "self-host.md"
ENV_EXAMPLE = SELF_HOST / "env.example"
ROOT_DOCKERFILE = ROOT / "Dockerfile"

FORBIDDEN_ENV = (
    "RAILWAY_PUBLIC_DOMAIN",
    "COMET_STRIPE_TEST_KEY",
    "COMET_STRIPE_WEBHOOK_SECRET",
    "COMET_STRIPE_STARTER_PRICE",
    "COMET_STRIPE_AGENCY_PRICE",
    "COMET_RESEND_DELIVERY",
    "COMET_RESEND_API_KEY",
    "RESEND_API_KEY",
    "COMET_UNIPILE_LIVE_DELIVERY",
    "COMET_UNIPILE_V2",
    "COMET_PROSPECT_OUTREACH",
    "COMET_AUTONOMOUS_OUTREACH",
    "COMET_NEWSLETTER_BROADCASTS",
    "COMET_SIGNUP",
    "COMET_LOGIN_EMAIL",
)

PRODUCTION_URL = re.compile(
    r"https?://(?!127\.0\.0\.1|localhost)[^\s)\"']+",
    re.IGNORECASE,
)
HARDCODED_PASSWORD = re.compile(
    r"(?i)(POSTGRES_PASSWORD|COMET_STRIPE_TEST_KEY|API_KEY)\s*[:=]\s*['\"]?(?!replace-after-running-setup|\$\{)[^\s'\"]{8,}"
)
PUBLISHED_PORT = re.compile(r"""['\"]?(?:0\.0\.0\.0:|:::)?(\d+):(\d+)['\"]?""")


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


class SelfHostPackageTest(unittest.TestCase):
    def test_required_files_exist(self):
        for path in (
            COMPOSE,
            ENV_EXAMPLE,
            DOCS,
            ROOT_DOCKERFILE,
            SELF_HOST / "Dockerfile.loopback",
            SELF_HOST / "setup.sh",
            SELF_HOST / "init.sh",
            SELF_HOST / "backup.sh",
            SELF_HOST / "restore.sh",
            SELF_HOST / "upgrade.sh",
        ):
            self.assertTrue(path.is_file(), path)

    def test_compose_reuses_root_dockerfile(self):
        text = read(COMPOSE)
        self.assertIn("dockerfile: Dockerfile", text)
        self.assertIn("context: ../..", text)
        self.assertNotIn("COMET_SEED=1", text)
        self.assertRegex(text, r'command:\s*\["/usr/local/bin/comet",\s*"init"')

    def test_published_ports_are_loopback_only(self):
        text = read(COMPOSE)
        self.assertIn("127.0.0.1:${HARKSOME_PORT:-4317}:8080", text)
        postgres_block = text.split("harksome:", 1)[0]
        self.assertNotIn("ports:", postgres_block)
        for match in re.finditer(r"^\s+-\s+[\"']?([^\"'\n]+)[\"']?\s*$", text, re.M):
            value = match.group(1)
            if re.search(r"\d+:\d+", value):
                self.assertTrue(
                    value.startswith("127.0.0.1:"),
                    f"published port is not loopback-only: {value}",
                )
                self.assertNotIn("0.0.0.0", value)

    def test_compose_omits_hosted_delivery_and_payment_settings(self):
        text = read(COMPOSE)
        for key in FORBIDDEN_ENV:
            self.assertNotIn(key, text)
        self.assertNotRegex(text, r"(?m)^\s+PORT:")
        self.assertIn('COMET_PORT: "4317"', text)
        self.assertIn("internal: true", text)

    def test_no_hardcoded_passwords_or_production_urls(self):
        files = [
            COMPOSE,
            ENV_EXAMPLE,
            DOCS,
            SELF_HOST / "setup.sh",
            SELF_HOST / "init.sh",
            SELF_HOST / "backup.sh",
            SELF_HOST / "restore.sh",
            SELF_HOST / "upgrade.sh",
            SELF_HOST / "Dockerfile.loopback",
        ]
        for path in files:
            text = read(path)
            self.assertIsNone(
                HARDCODED_PASSWORD.search(text),
                f"possible hardcoded secret in {path}",
            )
            if path == DOCS:
                for url in PRODUCTION_URL.findall(text):
                    self.assertTrue(
                        url.startswith("https://docs.docker.com/"),
                        f"unexpected URL in docs: {url}",
                    )
            else:
                self.assertIsNone(
                    PRODUCTION_URL.search(text),
                    f"unexpected URL in {path}",
                )
        example = read(ENV_EXAMPLE)
        self.assertIn("POSTGRES_PASSWORD=replace-after-running-setup", example)
        self.assertNotRegex(example, r"POSTGRES_PASSWORD=.+[A-Za-z0-9]{12,}")

    def test_docs_cover_mac_linux_compose_and_credentials(self):
        text = read(DOCS)
        for needle in (
            "Self Host",
            "One Company",
            "$99/month",
            "Agency",
            "$499/month",
            "macOS",
            "Linux",
            "docker compose",
            "127.0.0.1",
            "human_token",
            "setup.sh",
            "init.sh",
            "backup.sh",
            "restore.sh",
            "RAILWAY_PUBLIC_DOMAIN",
            "owner token",
        ):
            self.assertIn(needle, text)
        self.assertNotIn("railway.app", text)
        self.assertNotIn("up.railway.app", text)

    def test_scripts_are_executable_and_parse(self):
        for name in ("setup.sh", "init.sh", "backup.sh", "restore.sh", "upgrade.sh"):
            path = SELF_HOST / name
            mode = path.stat().st_mode
            self.assertTrue(mode & stat.S_IXUSR, f"{name} is not executable")
            subprocess.run(["bash", "-n", str(path)], check=True)

    def test_setup_refuses_overwrite_and_hides_password(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            shutil.copy(SELF_HOST / "setup.sh", work / "setup.sh")
            env_path = work / ".env"
            env_path.write_text("POSTGRES_PASSWORD=already-present\n", encoding="utf-8")
            result = subprocess.run(
                ["bash", str(work / "setup.sh")],
                cwd=work,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("already exists", result.stderr)
            self.assertEqual(env_path.read_text(encoding="utf-8"), "POSTGRES_PASSWORD=already-present\n")

        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            shutil.copy(SELF_HOST / "setup.sh", work / "setup.sh")
            result = subprocess.run(
                ["bash", str(work / "setup.sh")],
                cwd=work,
                capture_output=True,
                text=True,
                check=True,
            )
            written = (work / ".env").read_text(encoding="utf-8")
            password = [
                line.split("=", 1)[1]
                for line in written.splitlines()
                if line.startswith("POSTGRES_PASSWORD=")
            ][0]
            self.assertGreaterEqual(len(password), 32)
            self.assertNotIn(password, result.stdout)
            self.assertNotIn(password, result.stderr)
            mode = (work / ".env").stat().st_mode
            self.assertEqual(stat.S_IMODE(mode), 0o600)

    def test_init_script_does_not_print_tokens(self):
        text = read(SELF_HOST / "init.sh")
        self.assertIn("self-host-init.json", text)
        self.assertIn("does not print tokens", text)
        self.assertNotIn("cat \"${outfile}\"", text)
        self.assertIn("/usr/local/bin/comet", text)

    def test_restore_requires_confirm(self):
        result = subprocess.run(
            ["bash", str(SELF_HOST / "restore.sh")],
            cwd=SELF_HOST,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CONFIRM=yes", result.stderr)

    def test_root_server_bind_and_cli_are_unchanged(self):
        main = read(ROOT / "src" / "main.rs")
        self.assertIn('env::var("RAILWAY_PUBLIC_DOMAIN")', main)
        self.assertIn("[127, 0, 0, 1]", main)
        self.assertIn('Some("init")', main)
        dockerfile = read(ROOT_DOCKERFILE)
        self.assertIn('CMD ["/usr/local/bin/comet", "serve"]', dockerfile)
        self.assertIn("USER 65534:65534", dockerfile)

    @unittest.skipUnless(shutil.which("docker"), "docker is not installed")
    def test_compose_config_if_available(self):
        compose = shutil.which("docker")
        env = os.environ.copy()
        env.update(
            {
                "POSTGRES_USER": "harksome",
                "POSTGRES_DB": "harksome",
                "POSTGRES_PASSWORD": "fictional-selfhost-db-password",
                "HARKSOME_PORT": "4317",
            }
        )
        result = subprocess.run(
            [
                compose,
                "compose",
                "-f",
                str(COMPOSE),
                "--project-directory",
                str(SELF_HOST),
                "--profile",
                "bootstrap",
                "config",
                "--format",
                "json",
            ],
            cwd=SELF_HOST,
            env=env,
            capture_output=True,
            text=True,
        )
        if result.returncode != 0 and "compose" in (result.stderr + result.stdout).lower():
            self.skipTest(f"docker compose unavailable: {result.stderr.strip()}")
        self.assertEqual(result.returncode, 0, result.stderr)
        rendered = json.loads(result.stdout)
        self.assertNotIn("ports", rendered["services"]["harksome"])
        self.assertEqual(set(rendered["services"]["harksome"]["networks"]), {"internal"})
        self.assertTrue(rendered["networks"]["internal"]["internal"])
        ports = rendered["services"]["gateway"]["ports"]
        self.assertEqual(len(ports), 1)
        published = ports[0]
        self.assertEqual(str(published.get("host_ip")), "127.0.0.1")
        self.assertEqual(int(published.get("published")), 4317)
        self.assertEqual(int(published.get("target")), 8080)
        self.assertNotIn("ports", rendered["services"]["postgres"])
        harksome_env = rendered["services"]["harksome"].get("environment") or {}
        for key in FORBIDDEN_ENV:
            self.assertNotIn(key, harksome_env)
        self.assertNotIn("PORT", harksome_env)
        self.assertEqual(harksome_env.get("COMET_PORT"), "4317")
        init_cmd = rendered["services"]["init"]["command"]
        self.assertEqual(init_cmd[:2], ["/usr/local/bin/comet", "init"])
        loopback = rendered["services"]["loopback"]
        self.assertEqual(loopback.get("network_mode"), "service:harksome")


if __name__ == "__main__":
    sys.exit(0 if unittest.main(verbosity=2, exit=False).result.wasSuccessful() else 1)
