#!/usr/bin/env python3
"""Unit tests for the Comet black-box E2E harness safety guardrails and helpers."""

import hashlib
import hmac
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import comet_e2e


class GuardrailsTest(unittest.TestCase):
    def test_accepts_disposable_local_database_urls(self):
        for url in [
            "postgres://postgres:disposable@127.0.0.1:5432/comet_e2e",
            "postgresql://postgres:disposable@localhost:5432/comet_e2e",
            "postgresql://postgres:disposable@[::1]:5432/comet_e2e",
            "postgresql:///comet_e2e?host=/tmp",
            "postgresql://comet_e2e@/comet_e2e?host=/tmp/comet-e2e-sock",
        ]:
            comet_e2e.assert_local_database_url(url)

    def test_refuses_remote_or_production_database_urls(self):
        for url in [
            "postgres://postgres:secret@postgres.railway.internal:5432/railway",
            "postgres://postgres:secret@roundhouse.proxy.rlwy.net:12345/railway",
            "postgresql://user:pass@db.example.com:5432/prod",
            "postgresql:///prod?host=db.example.com",
            "http://127.0.0.1:5432/comet",
        ]:
            with self.assertRaises(ValueError, msg=url):
                comet_e2e.assert_local_database_url(url)

    def test_refuses_non_loopback_http_client(self):
        for host in ["comet.up.railway.app", "10.0.0.5", "example.com"]:
            with self.assertRaises(ValueError, msg=host):
                comet_e2e.CometClient(host, 4317)
        for host in ["127.0.0.1", "localhost", "::1"]:
            client = comet_e2e.CometClient(host, 4317)
            self.assertEqual(client.host, host)

    def test_child_env_strips_remote_and_live_provider_variables(self):
        with patch.dict(
            os.environ,
            {
                "RAILWAY_PUBLIC_DOMAIN": "comet-prod.up.railway.app",
                "COMET_HOST": "comet-prod.up.railway.app",
                "PORT": "8080",
                "COMET_SEED": "1",
                "COMET_PROSPECT_OUTREACH": "do-not-inherit",
                "COMET_NEWSLETTER_TEST_RECIPIENT": "do-not-inherit",
                "RESEND_API_KEY": "do-not-inherit",
                "COMET_RESEND_WEBHOOK_SECRET": "do-not-inherit",
                "COMET_RESEND_API_KEY": "do-not-inherit",
                "COMET_RESEND_DELIVERY": "do-not-inherit",
                "COMET_UNIPILE_LIVE_DELIVERY": "enabled",
                "COMET_UNIPILE_WORKSPACE_ALLOWLIST": "ws=UNIPILE_A",
                "COMET_UNIPILE_WEBHOOK_ENABLED": "1",
                "COMET_UNIPILE_WEBHOOK_SECRET": "do-not-inherit",
                "COMET_UNIPILE_WEBHOOK_AUTH": "do-not-inherit",
            },
        ):
            env = comet_e2e.child_env("postgres://postgres:x@127.0.0.1:5432/comet_e2e", 4512)
        for forbidden in (
            "RAILWAY_PUBLIC_DOMAIN",
            "COMET_HOST",
            "PORT",
            "COMET_PROSPECT_OUTREACH",
            "COMET_NEWSLETTER_TEST_RECIPIENT",
            "RESEND_API_KEY",
            "COMET_RESEND_WEBHOOK_SECRET",
            "COMET_RESEND_API_KEY",
            "COMET_RESEND_DELIVERY",
            "COMET_UNIPILE_LIVE_DELIVERY",
            "COMET_UNIPILE_WORKSPACE_ALLOWLIST",
            "COMET_UNIPILE_WEBHOOK_ENABLED",
            "COMET_UNIPILE_WEBHOOK_SECRET",
            "COMET_UNIPILE_WEBHOOK_AUTH",
        ):
            self.assertNotIn(forbidden, env)
        self.assertEqual(env["COMET_PORT"], "4512")
        self.assertEqual(env["COMET_SEED"], "0")

    def test_fictional_email_uses_reserved_invalid_domain(self):
        addr = comet_e2e.fictional_email("alex", tag="sim-bounce")
        self.assertTrue(addr.endswith("@example.invalid"), addr)
        self.assertIn("+sim-bounce@", addr)

    def test_unipile_webhook_signature_format(self):
        secret = "fictional-hmac-secret-1234567890"
        body = b'{"event":"mail_received"}'
        sig = comet_e2e.sign_unipile_webhook(secret, body, ts=1700000000)
        expected = hmac.new(secret.encode(), b"1700000000." + body, hashlib.sha256).hexdigest()
        self.assertEqual(sig, f"t=1700000000,v0={expected}")

    def test_delivery_reads_only_complete_loopback_listener(self):
        from delivery import listening_port

        self.assertIsNone(listening_port(b"Harksome listening on http://127.0.0.1:12"))
        self.assertIsNone(listening_port(b"Harksome listening on http://0.0.0.0:1234 "))
        self.assertIsNone(listening_port(b"Harksome listening on http://127.0.0.1:0 "))
        self.assertIsNone(listening_port(b"Harksome listening on http://127.0.0.1:65536 "))
        self.assertIsNone(listening_port(b"Comet listening on http://127.0.0.1:1234 (simulation only)"))
        self.assertEqual(listening_port(b"Harksome listening on http://127.0.0.1:1234 (simulation only)"), 1234)

    def test_worker_health_requires_explicit_boolean_true(self):
        ok, detail = comet_e2e.validate_worker_health_payload(b'{"worker_healthy": true, "db": "ok"}')
        self.assertTrue(ok)
        self.assertIn("worker_healthy=true", detail)

        # Empty DB-only /health returns (False, ...) -> PENDING (fails when gate required).
        ok_empty, _ = comet_e2e.validate_worker_health_payload(b"")
        self.assertFalse(ok_empty)

        # Missing worker_healthy field, false, non-boolean truthy, stopped worker, or non-JSON must fail!
        for bad in [
            b'{"worker": "running"}',
            b'{"status": "ok"}',
            b'{"worker_healthy": false}',
            b'{"worker_healthy": "true"}',
            b'{"worker_healthy": 1}',
            b'{"worker_healthy": null}',
            b'{"worker_healthy": true, "database_ready": false}',
            b'{"worker_healthy": true, "external_delivery": true}',
            b'{"worker_healthy": true, "worker": {"running": false}}',
            b"ok",
            b"[true]",
        ]:
            with self.assertRaises(AssertionError, msg=bad):
                comet_e2e.validate_worker_health_payload(bad)

    def test_console_browser_output_requires_explicit_success_marker(self):
        comet_e2e.validate_console_browser_output(0, "ALL E2E CHECKS PASSED (desktop + phone)\n", "")
        # Exit 0 without the explicit stdout success marker must fail.
        with self.assertRaises(AssertionError):
            comet_e2e.validate_console_browser_output(0, "", "")
        with self.assertRaises(AssertionError):
            comet_e2e.validate_console_browser_output(0, "done\n", "ALL E2E CHECKS PASSED")
        with self.assertRaises(AssertionError):
            comet_e2e.validate_console_browser_output(1, "ALL E2E CHECKS PASSED\n", "")

    def test_unipile_account_bind_uses_psql_stdin_not_dash_c(self):
        cmd, sql = comet_e2e.build_unipile_account_bind_cmd(
            "psql",
            "postgres://postgres:x@127.0.0.1:5432/comet_e2e",
            "11111111-1111-1111-1111-111111111111",
            "22222222-2222-2222-2222-222222222222",
            "acc_fictional_1",
        )
        self.assertNotIn("-c", cmd)
        self.assertIn("ws_id=11111111-1111-1111-1111-111111111111", cmd)
        self.assertIn("sender_id=22222222-2222-2222-2222-222222222222", cmd)
        self.assertIn("acct_id=acc_fictional_1", cmd)
        self.assertIn(":'ws_id'::uuid", sql)
        self.assertIn(":'sender_id'::uuid", sql)
        self.assertIn(":'acct_id'", sql)

    def test_unipile_email_webhook_payload_carries_positive_inbound_direction_proof(self):
        event = comet_e2e.build_unipile_email_webhook_payload(
            "acc_fictional_1",
            "desk@example.invalid",
            "prospect@example.invalid",
            "Re: Follow-up",
            "STOP",
            prefix="optout",
        )
        self.assertEqual(event["account_id"], "acc_fictional_1")
        self.assertEqual(event["type"], "email.new")
        payload = event["payload"]
        self.assertEqual(payload["role"], "inbox")
        self.assertEqual(payload["from_attendee"], {"identifier": "prospect@example.invalid"})
        self.assertEqual(payload["to_attendees"], [{"identifier": "desk@example.invalid"}])
        self.assertTrue(payload["thread_id"].startswith("thr_optout_"))
        self.assertTrue(payload["date"].endswith("Z"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
