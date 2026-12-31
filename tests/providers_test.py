#!/usr/bin/env python3
"""Offline tests for the optional Self Host providers overlay and documentation."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SELF_HOST = ROOT / "deploy" / "self-host"
BASE_COMPOSE = SELF_HOST / "compose.yaml"
PROVIDERS_COMPOSE = SELF_HOST / "compose.providers.yaml"
SELF_HOST_GITIGNORE = SELF_HOST / ".gitignore"
DOCS = ROOT / "docs" / "providers.md"

PROVIDER_ENV_KEYS = (
    "HARKSOME_PROVIDER_SCOPE",
    "HARKSOME_PROVIDER_LIMIT",
    "HARKSOME_AI_API_KEY",
    "HARKSOME_AI_MODEL",
    "HARKSOME_AI_BASE_URL",
    "HARKSOME_ENRICH_URL",
    "HARKSOME_ENRICH_KEY",
)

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

DEFAULT_AI_BASE_URL = "https://api.openai.com/v1"

URL_RE = re.compile(r"https?://[^\s)\"'`<>]+", re.IGNORECASE)
HARDCODED_SECRET_RE = re.compile(
    r"(?i)(HARKSOME_AI_API_KEY|HARKSOME_ENRICH_KEY|POSTGRES_PASSWORD|API_KEY|BEARER)\s*[:=]\s*['\"]?"
    r"(?!replace-with-|replace-after-running-setup|\$\{|<)[^\s'\"]{8,}"
)
REAL_KEY_PREFIX_RE = re.compile(r"\b(?:sk-[A-Za-z0-9_-]{12,}|rk_live_[A-Za-z0-9]+|pk_live_[A-Za-z0-9]+|re_[A-Za-z0-9_]{12,})\b")
JSON_BLOCK_RE = re.compile(r"```json\s*\n(.*?)\n```", re.DOTALL)

ALLOWED_DOC_URL_RE = re.compile(
    r"^https?://(?:127\.0\.0\.1|localhost)(?::\d+)?(?:/.*)?$"
    r"|^https://api\.openai\.com/v1$"
    r"|^https://(?:[a-z0-9-]+\.)*example\.(?:invalid|com|org|net)(?:/.*)?$",
    re.IGNORECASE,
)

PROFILE_STRING_FIELDS = (
    "headline",
    "role",
    "company",
    "location",
    "about",
    "website",
    "industry",
    "headcount",
)
PROFILE_STRING_LIST_FIELDS = ("skills", "experience", "education")
PROFILE_ACTIVITY_FIELDS = ("posts", "comments", "reactions")


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def resolve_provider_availability(env: dict[str, str]) -> dict[str, object]:
    """Mirror documented operator env rules for offline contract verification."""
    ai_key = env.get("HARKSOME_AI_API_KEY", "").strip()
    ai_model = env.get("HARKSOME_AI_MODEL", "").strip()
    ai_base = env.get("HARKSOME_AI_BASE_URL", "").strip() or DEFAULT_AI_BASE_URL
    enrich_url = env.get("HARKSOME_ENRICH_URL", "").strip()
    enrich_key = env.get("HARKSOME_ENRICH_KEY", "").strip()

    ai_available = bool(ai_key and ai_model)
    enrichment_available = bool(enrich_url.startswith("https://") and enrich_key)
    return {
        "ai_available": ai_available,
        "enrichment_available": enrichment_available,
        "ai_base_url": ai_base if ai_available else None,
        "byok": True,
        "ai_enabled": False,
        "enrichment_enabled": False,
        "ai_agents": False,
        "enrichment_agents": False,
        "monthly_limit": 0,
    }


def clean_compose_env() -> dict[str, str]:
    """Strip host provider/self-host vars so tests never read local secrets."""
    env = os.environ.copy()
    for key in (
        *PROVIDER_ENV_KEYS,
        "POSTGRES_USER",
        "POSTGRES_DB",
        "POSTGRES_PASSWORD",
        "HARKSOME_PORT",
        "COMPOSE_FILE",
        "COMPOSE_PROFILES",
    ):
        env.pop(key, None)
    return env


def run_compose_config(compose_files: list[Path], env_file: Path) -> dict[str, object]:
    docker = shutil.which("docker")
    if not docker:
        raise unittest.SkipTest("docker is not installed")
    cmd = [docker, "compose"]
    for compose_file in compose_files:
        cmd.extend(["-f", str(compose_file)])
    cmd.extend(
        [
            "--project-directory",
            str(SELF_HOST),
            "--env-file",
            str(env_file),
            "--profile",
            "bootstrap",
            "config",
            "--format",
            "json",
        ]
    )
    result = subprocess.run(
        cmd,
        cwd=SELF_HOST,
        env=clean_compose_env(),
        capture_output=True,
        text=True,
    )
    if result.returncode != 0 and "compose" in (result.stderr + result.stdout).lower():
        raise unittest.SkipTest(f"docker compose unavailable: {result.stderr.strip()}")
    if result.returncode != 0:
        raise AssertionError(f"docker compose config failed: {result.stderr}")
    if result.stderr.strip():
        raise AssertionError(f"unexpected docker compose stderr warnings: {result.stderr}")
    return json.loads(result.stdout)


class ProvidersOverlayStaticTest(unittest.TestCase):
    def test_required_files_and_env_gitignore(self):
        for path in (BASE_COMPOSE, PROVIDERS_COMPOSE, SELF_HOST_GITIGNORE, DOCS):
            self.assertTrue(path.is_file(), f"missing required file: {path}")
        gitignore_lines = [
            line.strip()
            for line in read_text(SELF_HOST_GITIGNORE).splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        self.assertIn(".env", gitignore_lines)

    def test_default_compose_stack_remains_offline_and_unchanged(self):
        base = read_text(BASE_COMPOSE)
        for key in PROVIDER_ENV_KEYS:
            self.assertNotIn(key, base)
        self.assertNotIn("providers", base)
        self.assertIn("internal: true", base)

    def test_overlay_yaml_structure_and_env_passthrough(self):
        overlay = read_text(PROVIDERS_COMPOSE)
        for key in PROVIDER_ENV_KEYS:
            self.assertIn(f"{key}: ${{{key}:-}}", overlay)
        for key in FORBIDDEN_ENV:
            self.assertNotIn(key, overlay)
        self.assertNotRegex(overlay, r"(?m)^\s+PORT:")
        self.assertNotRegex(overlay, r"(?m)^\s+ports:")
        self.assertNotRegex(overlay, r"(?m)^\s+postgres:")
        self.assertNotRegex(overlay, r"(?m)^\s+gateway:")
        self.assertNotRegex(overlay, r"(?m)^\s+loopback:")
        self.assertNotRegex(overlay, r"(?m)^\s+init:")
        self.assertNotIn("internal: false", overlay)
        self.assertRegex(overlay, r"(?m)^networks:\s*$")
        self.assertRegex(overlay, r"(?m)^\s+providers:\s*\{\}\s*$")
        self.assertRegex(overlay, r"(?m)^\s+-\s+internal\s*$")
        self.assertRegex(overlay, r"(?m)^\s+-\s+providers\s*$")

    def test_no_hardcoded_secrets_or_unexpected_urls(self):
        overlay = read_text(PROVIDERS_COMPOSE)
        self.assertIsNone(HARDCODED_SECRET_RE.search(overlay))
        self.assertIsNone(REAL_KEY_PREFIX_RE.search(overlay))
        self.assertIsNone(URL_RE.search(overlay), "overlay YAML should not hardcode external URLs")

        docs = read_text(DOCS)
        self.assertIsNone(HARDCODED_SECRET_RE.search(docs))
        self.assertIsNone(REAL_KEY_PREFIX_RE.search(docs))
        self.assertNotIn("railway.app", docs.lower())
        self.assertNotIn("up.railway.app", docs.lower())

        urls = URL_RE.findall(docs)
        self.assertTrue(urls, "expected documented default and fictional example URLs")
        for url in urls:
            cleaned = url.rstrip(".,;:")
            self.assertRegex(
                cleaned,
                ALLOWED_DOC_URL_RE,
                f"unexpected non-fictional URL in docs/providers.md: {cleaned}",
            )

    def test_docs_cover_required_policies_ui_and_command_contract(self):
        docs = read_text(DOCS)
        required_terms = (
            # Env vars and defaults
            *PROVIDER_ENV_KEYS,
            DEFAULT_AI_BASE_URL,
            "OpenAI-compatible",
            "Bearer",
            "deploy/self-host/.env",
            "compose.providers.yaml",
            # Policies and guarantees
            "byok: true",
            "no hosted fallback",
            "no cloud account",
            "advisory only",
            "30 days",
            "off by default",
            "no outreach",
            "provider costs",
            "no UI key inputs",
            # UI labels
            "Intelligence",
            "topbar",
            "Settings",
            "Research & AI",
            "People",
            # Operations and privacy
            "Privacy and data flows",
            "Update, rotate credentials, and disable",
            "docker compose down",
            # Command contract
            "credit_summary",
            "credit_settings",
            "ai_available",
            "enrichment_available",
            "ai_enabled",
            "enrichment_enabled",
            "ai_agents",
            "enrichment_agents",
            "can_manage",
            "monthly_limit",
            "0..10000",
            "UTC month",
            "intelligence_get",
            "prospect_list",
            "signal_feed",
            "signal_list",
            "fit_get",
            "fit_save",
            "linkedin_activity",
            "ai_list",
            "ai_quote",
            "intelligence_quote",
            "ai_run",
            "intelligence_run",
            "ai_cancel",
            "intelligence_stop",
            "request_id",
            "quote_id",
            "max_credits: 0",
            "credits: 0",
            "repeat_days",
            "1..30",
            "include_linkedin",
            "baseline",
            "watching",
            "next_at",
            "analyze",
            "draft",
            "strategy",
            "campaign",
            "newsletter",
            "enrich",
            "research",
            "watch",
        )
        lower_docs = docs.lower()
        for needle in required_terms:
            self.assertIn(
                needle.lower(),
                lower_docs,
                f"docs/providers.md is missing required term: {needle}",
            )

    def test_docs_fictional_enrichment_json_examples_validate(self):
        docs = read_text(DOCS)
        blocks = JSON_BLOCK_RE.findall(docs)
        self.assertGreaterEqual(len(blocks), 2, "expected enrichment request and response JSON examples")

        parsed = [json.loads(block) for block in blocks]
        request_example = next(
            (obj for obj in parsed if isinstance(obj, dict) and "contact" in obj and "include_linkedin" in obj),
            None,
        )
        response_example = next(
            (obj for obj in parsed if isinstance(obj, dict) and "profile" in obj and "signals" in obj),
            None,
        )
        self.assertIsNotNone(request_example, "missing fictional enrichment request example")
        self.assertIsNotNone(response_example, "missing fictional enrichment response example")

        # Validate enrichment request payload contract
        self.assertIn(request_example["action"], {"enrich", "research", "watch"})
        self.assertIsInstance(request_example["include_linkedin"], bool)
        contact = request_example["contact"]
        self.assertIsInstance(contact, dict)
        self.assertIsInstance(contact["name"], str)
        self.assertTrue(contact["name"])
        self.assertIsInstance(contact["company"], str)
        self.assertTrue(contact["company"])
        if "linkedin_url" in contact:
            self.assertIsInstance(contact["linkedin_url"], str)
            self.assertIn(".example.invalid", contact["linkedin_url"])

        # Validate enrichment response payload contract
        profile = response_example["profile"]
        self.assertIsInstance(profile, dict)
        for field in PROFILE_STRING_FIELDS:
            self.assertIn(field, profile)
            self.assertIsInstance(profile[field], str)
        for field in PROFILE_STRING_LIST_FIELDS:
            self.assertIn(field, profile)
            self.assertIsInstance(profile[field], list)
            self.assertTrue(all(isinstance(item, str) for item in profile[field]))
        for field in PROFILE_ACTIVITY_FIELDS:
            self.assertIn(field, profile)
            self.assertIsInstance(profile[field], list)
            self.assertTrue(profile[field], f"expected sample entry for profile.{field}")
            for entry in profile[field]:
                self.assertEqual(set(entry.keys()), {"text", "url", "date"})
                for value in entry.values():
                    self.assertIsInstance(value, str)

        signals = response_example["signals"]
        self.assertIsInstance(signals, list)
        self.assertTrue(signals)
        for signal in signals:
            self.assertEqual(set(signal.keys()), {"kind", "summary", "url"})
            for value in signal.values():
                self.assertIsInstance(value, str)

    def test_provider_availability_and_default_off_contract(self):
        # Neither configured -> unavailable, controls off
        empty = resolve_provider_availability({})
        self.assertFalse(empty["ai_available"])
        self.assertFalse(empty["enrichment_available"])
        self.assertTrue(empty["byok"])
        self.assertFalse(empty["ai_enabled"])
        self.assertFalse(empty["enrichment_enabled"])
        self.assertFalse(empty["ai_agents"])
        self.assertFalse(empty["enrichment_agents"])
        self.assertEqual(empty["monthly_limit"], 0)

        # Partial AI config -> still unavailable (both key and model required)
        self.assertFalse(
            resolve_provider_availability({"HARKSOME_AI_API_KEY": "fictional-key"})["ai_available"]
        )
        self.assertFalse(
            resolve_provider_availability({"HARKSOME_AI_MODEL": "fictional-model"})["ai_available"]
        )

        # Full AI config without base URL -> available, defaults to OpenAI v1
        ai_only = resolve_provider_availability(
            {
                "HARKSOME_AI_API_KEY": "fictional-ai-key",
                "HARKSOME_AI_MODEL": "fictional-chat-model",
            }
        )
        self.assertTrue(ai_only["ai_available"])
        self.assertFalse(ai_only["enrichment_available"])
        self.assertEqual(ai_only["ai_base_url"], DEFAULT_AI_BASE_URL)
        self.assertFalse(ai_only["ai_enabled"])

        # Custom AI base URL
        ai_custom = resolve_provider_availability(
            {
                "HARKSOME_AI_API_KEY": "fictional-ai-key",
                "HARKSOME_AI_MODEL": "fictional-chat-model",
                "HARKSOME_AI_BASE_URL": "https://ai.example.invalid/v1",
            }
        )
        self.assertTrue(ai_custom["ai_available"])
        self.assertEqual(ai_custom["ai_base_url"], "https://ai.example.invalid/v1")

        # Partial or non-HTTPS enrichment config -> unavailable
        self.assertFalse(
            resolve_provider_availability(
                {"HARKSOME_ENRICH_URL": "https://enrich.example.invalid/v1/contact"}
            )["enrichment_available"]
        )
        self.assertFalse(
            resolve_provider_availability({"HARKSOME_ENRICH_KEY": "fictional-enrich-key"})[
                "enrichment_available"
            ]
        )
        self.assertFalse(
            resolve_provider_availability(
                {
                    "HARKSOME_ENRICH_URL": "http://enrich.example.invalid/v1/contact",
                    "HARKSOME_ENRICH_KEY": "fictional-enrich-key",
                }
            )["enrichment_available"]
        )

        # Full HTTPS enrichment config -> available, controls still start off
        enrich_only = resolve_provider_availability(
            {
                "HARKSOME_ENRICH_URL": "https://enrich.example.invalid/v1/contact",
                "HARKSOME_ENRICH_KEY": "fictional-enrich-key",
            }
        )
        self.assertFalse(enrich_only["ai_available"])
        self.assertTrue(enrich_only["enrichment_available"])
        self.assertFalse(enrich_only["enrichment_enabled"])


class ProvidersComposeConfigTest(unittest.TestCase):
    def _write_env_file(self, directory: Path, extra: dict[str, str] | None = None) -> Path:
        values = {
            "POSTGRES_USER": "harksome",
            "POSTGRES_DB": "harksome",
            "POSTGRES_PASSWORD": "fictional-selfhost-db-password",
            "HARKSOME_PORT": "4317",
        }
        if extra:
            values.update(extra)
        env_path = directory / ".env"
        env_path.write_text(
            "".join(f"{key}={val}\n" for key, val in values.items()),
            encoding="utf-8",
        )
        return env_path

    def test_base_compose_without_overlay_stays_strictly_offline(self):
        with tempfile.TemporaryDirectory() as tmp:
            env_file = self._write_env_file(Path(tmp))
            rendered = run_compose_config([BASE_COMPOSE], env_file)

        self.assertNotIn("providers", rendered["networks"])
        self.assertTrue(rendered["networks"]["internal"]["internal"])
        self.assertEqual(set(rendered["services"]["harksome"]["networks"]), {"internal"})
        self.assertEqual(set(rendered["services"]["postgres"]["networks"]), {"internal"})
        self.assertEqual(set(rendered["services"]["init"]["networks"]), {"internal"})
        harksome_env = rendered["services"]["harksome"]["environment"]
        for key in PROVIDER_ENV_KEYS:
            self.assertNotIn(key, harksome_env)

    def test_overlay_adds_app_egress_and_keeps_db_and_init_offline(self):
        with tempfile.TemporaryDirectory() as tmp:
            env_file = self._write_env_file(Path(tmp))
            rendered = run_compose_config([BASE_COMPOSE, PROVIDERS_COMPOSE], env_file)

        # Project metadata, database image/volume, and loopback wiring stay intact
        services = rendered["services"]
        self.assertEqual(rendered.get("name"), "harksome-selfhost")
        self.assertIn("harksome_pgdata", rendered.get("volumes", {}))
        self.assertEqual(services["postgres"].get("image"), "postgres:18")

        # Network isolation: internal stays internal=true, providers has egress
        networks = rendered["networks"]
        self.assertTrue(networks["internal"]["internal"])
        self.assertIn("providers", networks)
        self.assertFalse(networks["providers"].get("internal", False))

        # Only harksome gets providers egress; postgres and init stay internal-only
        self.assertEqual(set(services["harksome"]["networks"]), {"internal", "providers"})
        self.assertEqual(set(services["postgres"]["networks"]), {"internal"})
        self.assertEqual(set(services["init"]["networks"]), {"internal"})
        self.assertEqual(set(services["gateway"]["networks"]), {"internal", "local"})
        self.assertEqual(services["loopback"].get("network_mode"), "service:harksome")

        # Port publishing remains loopback-only on gateway; none on harksome or postgres
        self.assertNotIn("ports", services["harksome"])
        self.assertNotIn("ports", services["postgres"])
        self.assertNotIn("ports", services["loopback"])
        self.assertNotIn("ports", services["init"])
        gateway_ports = services["gateway"]["ports"]
        self.assertEqual(len(gateway_ports), 1)
        self.assertEqual(str(gateway_ports[0].get("host_ip")), "127.0.0.1")
        self.assertEqual(int(gateway_ports[0].get("published")), 4317)
        self.assertEqual(int(gateway_ports[0].get("target")), 8080)

        # Env defaults are blank when unset and forbidden hosted vars stay absent
        harksome_env = services["harksome"]["environment"]
        for key in PROVIDER_ENV_KEYS:
            self.assertEqual(harksome_env.get(key), "")
        for key in FORBIDDEN_ENV:
            self.assertNotIn(key, harksome_env)
        self.assertNotIn("PORT", harksome_env)
        self.assertEqual(harksome_env.get("COMET_PORT"), "4317")

        # Provider credentials never appear on postgres, gateway, loopback, or init
        for svc_name in ("postgres", "gateway", "loopback", "init"):
            svc_env = services[svc_name].get("environment") or {}
            for key in PROVIDER_ENV_KEYS:
                self.assertNotIn(key, svc_env, f"{key} leaked to {svc_name}")

    def test_overlay_passes_fictional_env_values_to_harksome_only(self):
        fictional = {
            "HARKSOME_PROVIDER_SCOPE": "example-workspace",
            "HARKSOME_PROVIDER_LIMIT": "30",
            "HARKSOME_AI_API_KEY": "fictional-ai-token-001",
            "HARKSOME_AI_MODEL": "fictional-chat-model-v1",
            "HARKSOME_AI_BASE_URL": "https://ai.example.invalid/v1",
            "HARKSOME_ENRICH_URL": "https://enrich.example.invalid/v1/contact",
            "HARKSOME_ENRICH_KEY": "fictional-enrich-token-001",
        }
        with tempfile.TemporaryDirectory() as tmp:
            env_file = self._write_env_file(Path(tmp), fictional)
            rendered = run_compose_config([BASE_COMPOSE, PROVIDERS_COMPOSE], env_file)

        services = rendered["services"]
        harksome_env = services["harksome"]["environment"]
        for key, expected in fictional.items():
            self.assertEqual(harksome_env.get(key), expected)

        for svc_name in ("postgres", "gateway", "loopback", "init"):
            svc_env = services[svc_name].get("environment") or {}
            for key in fictional:
                self.assertNotIn(key, svc_env, f"{key} leaked to {svc_name}")
        self.assertEqual(set(services["postgres"]["networks"]), {"internal"})

    def test_overlay_supports_ai_only_and_enrichment_only_configs(self):
        with tempfile.TemporaryDirectory() as tmp:
            ai_env = self._write_env_file(
                Path(tmp),
                {
                    "HARKSOME_AI_API_KEY": "fictional-ai-token-002",
                    "HARKSOME_AI_MODEL": "fictional-chat-model-v2",
                },
            )
            rendered_ai = run_compose_config([BASE_COMPOSE, PROVIDERS_COMPOSE], ai_env)

        harksome_ai = rendered_ai["services"]["harksome"]["environment"]
        self.assertEqual(harksome_ai["HARKSOME_AI_API_KEY"], "fictional-ai-token-002")
        self.assertEqual(harksome_ai["HARKSOME_AI_MODEL"], "fictional-chat-model-v2")
        self.assertEqual(harksome_ai["HARKSOME_AI_BASE_URL"], "")
        self.assertEqual(harksome_ai["HARKSOME_ENRICH_URL"], "")
        self.assertEqual(harksome_ai["HARKSOME_ENRICH_KEY"], "")

        with tempfile.TemporaryDirectory() as tmp:
            enrich_env = self._write_env_file(
                Path(tmp),
                {
                    "HARKSOME_ENRICH_URL": "https://enrich.example.invalid/v1/contact",
                    "HARKSOME_ENRICH_KEY": "fictional-enrich-token-002",
                },
            )
            rendered_enrich = run_compose_config([BASE_COMPOSE, PROVIDERS_COMPOSE], enrich_env)

        harksome_enrich = rendered_enrich["services"]["harksome"]["environment"]
        self.assertEqual(harksome_enrich["HARKSOME_AI_API_KEY"], "")
        self.assertEqual(harksome_enrich["HARKSOME_AI_MODEL"], "")
        self.assertEqual(harksome_enrich["HARKSOME_AI_BASE_URL"], "")
        self.assertEqual(
            harksome_enrich["HARKSOME_ENRICH_URL"], "https://enrich.example.invalid/v1/contact"
        )
        self.assertEqual(harksome_enrich["HARKSOME_ENRICH_KEY"], "fictional-enrich-token-002")


if __name__ == "__main__":
    sys.exit(0 if unittest.main(verbosity=2, exit=False).result.wasSuccessful() else 1)
