#!/usr/bin/env python3
"""Local-only tests for the Harksome readiness monitor. No external network."""
from __future__ import annotations

import io
import json
import os
import socket
import subprocess
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "readiness.py"
sys.path.insert(0, str(ROOT / "scripts"))
import readiness  # noqa: E402

FICTIONAL_HOST = "crm.example.invalid"


def healthy_payload(**overrides):
    body = {
        "status": "ok",
        "database_ready": True,
        "simulation_only": True,
        "external_delivery": False,
        "prospect_outreach": False,
        "autonomous_outreach": False,
        "newsletters": False,
        "unipile_v2": False,
        "worker_healthy": True,
        "worker": {
            "status": "ok",
            "running": True,
            "successful_polls": 4,
            "consecutive_failures": 0,
            "last_poll_at": "2026-06-01T12:00:00Z",
        },
    }
    body.update(overrides)
    if "worker" in overrides:
        body["worker"] = overrides["worker"]
    return body


class FixtureState:
    def __init__(self) -> None:
        self.health_status = 200
        self.health_body = healthy_payload()
        self.health_headers = {
            "Content-Type": "application/json",
            "Cache-Control": "no-store",
        }
        self.oauth = False
        self.origin = ""
        self.delay = 0.0
        self.redirect_health = False
        self.console_html = b"<!doctype html><title>Harksome</title>"
        self.mcp_challenge = True
        self.auth_status = 401
        self.oauth_resource_mismatch = False


class Handler(BaseHTTPRequestHandler):
    state: FixtureState

    def log_message(self, format, *args):  # noqa: A003
        return

    def handle_one_request(self) -> None:
        try:
            super().handle_one_request()
        except BrokenPipeError:
            return

    def _send(self, status: int, body: bytes, headers: dict[str, str]) -> None:
        self.send_response(status)
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except BrokenPipeError:
            return

    def do_GET(self) -> None:  # noqa: N802
        state = self.state
        path = urlsplit(self.path).path
        if path == "/health":
            if state.delay:
                time.sleep(state.delay)
            if state.redirect_health:
                self.send_response(302)
                self.send_header("Location", "http://evil.example.invalid/health")
                self.end_headers()
                return
            body = json.dumps(state.health_body).encode("utf-8")
            self._send(state.health_status, body, dict(state.health_headers))
            return
        if path in ("/mcp", "/api/overview", "/api/console/state"):
            headers = {"Content-Type": "text/plain"}
            if path == "/mcp" and state.oauth and state.mcp_challenge:
                headers["WWW-Authenticate"] = (
                    f'Bearer resource_metadata="{state.origin}'
                    '/.well-known/oauth-protected-resource/mcp"'
                )
            self._send(state.auth_status, b"", headers)
            return
        if path in (
            "/.well-known/oauth-protected-resource/mcp",
            "/.well-known/oauth-authorization-server",
        ):
            if not state.oauth:
                self._send(404, b"", {"Content-Type": "text/plain"})
                return
            if path.endswith("/mcp"):
                resource = (
                    "https://other.example.invalid/mcp"
                    if state.oauth_resource_mismatch
                    else f"{state.origin}/mcp"
                )
                payload = {
                    "resource": resource,
                    "authorization_servers": [state.origin],
                    "scopes_supported": ["mcp:read", "mcp:write"],
                    "bearer_methods_supported": ["header"],
                    "resource_name": "Harksome MCP",
                }
            else:
                payload = {
                    "issuer": state.origin,
                    "authorization_endpoint": f"{state.origin}/oauth/authorize",
                    "token_endpoint": f"{state.origin}/oauth/token",
                    "revocation_endpoint": f"{state.origin}/oauth/revoke",
                    "registration_endpoint": f"{state.origin}/oauth/register",
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "code_challenge_methods_supported": ["S256"],
                    "scopes_supported": ["mcp:read", "mcp:write"],
                }
            body = json.dumps(payload).encode("utf-8")
            self._send(200, body, {"Content-Type": "application/json", "Cache-Control": "no-store"})
            return
        if path == "/":
            self._send(200, state.console_html, {"Content-Type": "text/html; charset=utf-8"})
            return
        self._send(404, b"", {"Content-Type": "text/plain"})


class ReadinessTest(unittest.TestCase):
    def setUp(self) -> None:
        self.state = FixtureState()
        handler = type("BoundHandler", (Handler,), {"state": self.state})
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.server.daemon_threads = True
        self.server.handle_error = lambda *_args, **_kwargs: None
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        host, port = self.server.server_address[:2]
        self.origin = f"http://{host}:{port}"
        self.state.origin = self.origin

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)

    def run_cli(self, *extra: str, timeout: float = 2.0) -> subprocess.CompletedProcess[str]:
        cmd = [
            sys.executable,
            "-B",
            str(SCRIPT),
            "--url",
            self.origin,
            "--timeout",
            str(timeout),
            "--json",
            *extra,
        ]
        return subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=10)

    def report(self, completed: subprocess.CompletedProcess[str]) -> dict:
        self.assertTrue(completed.stdout, completed.stderr)
        return json.loads(completed.stdout)

    def test_healthy_loopback_passes_without_oauth(self) -> None:
        completed = self.run_cli()
        report = self.report(completed)
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        self.assertTrue(report["ok"])
        self.assertFalse(report["expect_oauth"])
        names = {item["name"] for item in report["checks"]}
        self.assertTrue({"health", "worker", "safety", "auth_mcp", "oauth_resource"} <= names)

    def test_degraded_worker_http_200_fails_closed(self) -> None:
        self.state.health_body = healthy_payload(
            status="degraded",
            worker_healthy=False,
            worker={
                "status": "stopped",
                "running": False,
                "successful_polls": 4,
                "consecutive_failures": 0,
                "last_poll_at": "2026-06-01T12:00:00Z",
            },
        )
        completed = self.run_cli()
        report = self.report(completed)
        self.assertEqual(completed.returncode, 1)
        self.assertFalse(report["ok"])
        failed = {item["name"] for item in report["checks"] if not item["ok"]}
        self.assertIn("health", failed)
        self.assertIn("worker", failed)

    def test_missing_health_fields_fail_closed(self) -> None:
        self.state.health_body = {"status": "ok", "database_ready": True}
        completed = self.run_cli()
        self.assertEqual(completed.returncode, 1)
        report = self.report(completed)
        health = next(item for item in report["checks"] if item["name"] == "health")
        self.assertFalse(health["ok"])
        self.assertIn("missing fields", health["detail"])

    def test_safety_switch_on_fails_unless_allowed(self) -> None:
        self.state.health_body = healthy_payload(
            simulation_only=False,
            external_delivery=True,
            prospect_outreach=True,
        )
        blocked = self.run_cli()
        self.assertEqual(blocked.returncode, 1)
        allowed = self.run_cli("--allow-external-delivery", "--allow-prospect-outreach")
        self.assertEqual(allowed.returncode, 0, allowed.stdout + allowed.stderr)

    def test_unauthenticated_console_must_stay_401(self) -> None:
        self.state.auth_status = 200
        completed = self.run_cli()
        self.assertEqual(completed.returncode, 1)
        report = self.report(completed)
        failed = {item["name"] for item in report["checks"] if not item["ok"]}
        self.assertTrue({"auth_mcp", "auth_overview", "auth_console"} <= failed)

    def test_oauth_expected_on_https_style_fixture(self) -> None:
        self.state.oauth = True
        completed = self.run_cli("--expect-oauth")
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        mismatch = self.run_cli("--expect-no-oauth")
        self.assertEqual(mismatch.returncode, 1)

    def test_oauth_resource_mismatch_fails_closed(self) -> None:
        self.state.oauth = True
        self.state.oauth_resource_mismatch = True
        completed = self.run_cli("--expect-oauth")
        self.assertEqual(completed.returncode, 1)
        report = self.report(completed)
        oauth = next(item for item in report["checks"] if item["name"] == "oauth_resource")
        self.assertFalse(oauth["ok"])

    def test_timeout_fails_closed(self) -> None:
        self.state.delay = 1.0
        completed = self.run_cli(timeout=0.2)
        self.assertEqual(completed.returncode, 1)
        report = self.report(completed)
        self.assertTrue(report["timed_out"] or any(not item["ok"] for item in report["checks"]))
        health = next(item for item in report["checks"] if item["name"] == "health")
        self.assertFalse(health["ok"])
        self.assertIn("timed out", health["detail"])

    def test_redirect_is_not_followed(self) -> None:
        self.state.redirect_health = True
        completed = self.run_cli()
        self.assertEqual(completed.returncode, 1)
        report = self.report(completed)
        health = next(item for item in report["checks"] if item["name"] == "health")
        self.assertIn("redirected", health["detail"])

    def test_database_unavailable_fails(self) -> None:
        self.state.health_status = 503
        self.state.health_body = healthy_payload(status="unavailable", database_ready=False)
        completed = self.run_cli()
        self.assertEqual(completed.returncode, 1)

    def test_remote_http_is_rejected(self) -> None:
        completed = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--url", f"http://{FICTIONAL_HOST}"],
            check=False,
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(completed.returncode, 2)
        self.assertIn("HTTPS", completed.stderr)

    def test_credentials_in_url_are_rejected(self) -> None:
        with self.assertRaises(readiness.UsageError):
            readiness.parse_origin("https://user:pass@crm.example.invalid")

    def test_usage_error_exit_status(self) -> None:
        completed = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--timeout", "0"],
            check=False,
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(completed.returncode, 2)

    def test_env_host_builds_https_origin(self) -> None:
        with patch.dict(os.environ, {"COMET_HOST": FICTIONAL_HOST}, clear=False):
            self.assertEqual(readiness.origin_from_env(), f"https://{FICTIONAL_HOST}")

    def test_no_external_network_in_fixture(self) -> None:
        original = socket.create_connection

        def guarded(address, *args, **kwargs):
            host = address[0]
            if host not in {"127.0.0.1", "localhost"}:
                raise AssertionError(f"blocked external connect to {host}")
            return original(address, *args, **kwargs)

        with patch("socket.create_connection", side_effect=guarded):
            client = readiness.ProbeClient(self.origin, 2.0)
            status, _headers, body = client.request("GET", "/health")
        self.assertEqual(status, 200)
        self.assertIn(b"worker_healthy", body)

    def test_human_output_and_help(self) -> None:
        completed = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--url", self.origin, "--timeout", "2"],
            check=False,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        self.assertIn("result: ready", completed.stdout)
        help_run = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--help"],
            check=False,
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(help_run.returncode, 0)
        self.assertIn("Read-only Harksome", help_run.stdout)


class ParserTest(unittest.TestCase):
    def test_https_origin_expects_oauth_by_default(self) -> None:
        self.assertTrue(readiness.expect_oauth_default("https://crm.example.invalid"))
        self.assertFalse(readiness.expect_oauth_default("http://127.0.0.1:4317"))

    def test_main_json_report_shape(self) -> None:
        stdout = io.StringIO()
        with patch("sys.stdout", stdout):
            code = readiness.main(["--url", "http://example.invalid"])
        self.assertEqual(code, 2)


if __name__ == "__main__":
    unittest.main()
