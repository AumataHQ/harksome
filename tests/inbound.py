"""Black-box HTTP + MCP checks for Unipile webhook ingress.

Exercises the compiled Comet binary with zero external Python dependencies:
1. Default server fails closed on POST /webhooks/unipile (HTTP 503) and reports
   reply_list.ingestion == "not_connected".
2. Enabling webhook ingress without a secret fails closed on startup.
3. Configured server enforces HMAC-SHA256 (unipile-signature) and Unipile-Auth,
   deduplicates retries, fails closed without migration 0007's unipile_accounts
   table, and reports reply_list.ingestion == "unipile" over MCP.
"""

import hashlib
import hmac
import json
import os
import socket
import subprocess
import time
import unittest
from http.client import HTTPConnection
from urllib.parse import urlsplit
from uuid import uuid4

import integration


HMAC_SECRET = "fictional-e2e-unipile-hmac-secret-32"
AUTH_TOKEN = "fictional-e2e-unipile-auth-token-32"


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def sign(secret, raw_body, ts=None):
    t = str(int(time.time()) if ts is None else int(ts))
    mac = hmac.new(secret.encode(), t.encode() + b"." + raw_body, hashlib.sha256).hexdigest()
    return f"t={t},v0={mac}"


def post_raw(host, port, path, body, headers=None):
    conn = HTTPConnection(host, port, timeout=15)
    try:
        hdrs = {"Content-Type": "application/json", **(headers or {})}
        conn.request("POST", path, body, hdrs)
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


class InboundWebhookHTTP(integration.Comet):
    def test_disabled_by_default_fails_closed(self):
        body = json.dumps({"account_id": "acc_1", "event": "mail_received"}).encode()
        status, raw = post_raw(
            self.host,
            self.port,
            "/webhooks/unipile",
            body,
            {"unipile-signature": sign(HMAC_SECRET, body)},
        )
        self.assertEqual(status, 503, raw)
        self.assertEqual(self.call("reply_list")["ingestion"], "not_connected")

    def test_enabled_without_secret_refuses_to_start(self):
        bin_path = os.path.join(os.environ.get("CARGO_TARGET_DIR", "target"), "debug", "comet")
        env = {
            **os.environ,
            "COMET_PORT": str(free_port()),
            "COMET_UNIPILE_WEBHOOK_ENABLED": "1",
        }
        env.pop("COMET_UNIPILE_WEBHOOK_SECRET", None)
        env.pop("COMET_UNIPILE_WEBHOOK_AUTH", None)
        env.pop("RAILWAY_PUBLIC_DOMAIN", None)
        proc = subprocess.run(
            [bin_path, "serve"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("COMET_UNIPILE_WEBHOOK_SECRET", proc.stderr)

    def test_configured_server_authenticates_deduplicates_and_reports_ingestion(self):
        bin_path = os.path.join(os.environ.get("CARGO_TARGET_DIR", "target"), "debug", "comet")
        port = free_port()
        env = {
            **os.environ,
            "COMET_PORT": str(port),
            "COMET_UNIPILE_WEBHOOK_ENABLED": "1",
            "COMET_UNIPILE_WEBHOOK_SECRET": HMAC_SECRET,
            "COMET_UNIPILE_WEBHOOK_AUTH": AUTH_TOKEN,
        }
        env.pop("RAILWAY_PUBLIC_DOMAIN", None)
        proc = subprocess.Popen(
            [bin_path, "serve"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            for _ in range(100):
                if proc.poll() is not None:
                    self.fail(f"comet serve exited early: {proc.stderr.read()}")
                try:
                    conn = HTTPConnection("127.0.0.1", port, timeout=2)
                    conn.request("GET", "/health")
                    if conn.getresponse().status == 200:
                        conn.close()
                        break
                    conn.close()
                except OSError:
                    time.sleep(0.1)
            else:
                self.fail("Configured comet server did not become healthy")

            evt_id = "evt_http_" + str(uuid4())
            payload = {
                "id": evt_id,
                "account_id": "acc_http_unmapped",
                "account_provider": "GOOGLE",
                "type": "email.new",
                "payload": {
                    "id": "mail_" + str(uuid4()),
                    "from_attendee": {"identifier": "fictional@example.invalid"},
                    "subject": "Re: Hello",
                    "body_plain": "Testing HTTP webhook auth",
                },
            }
            raw = json.dumps(payload).encode()

            # Missing headers -> 401
            self.assertEqual(post_raw("127.0.0.1", port, "/webhooks/unipile", raw)[0], 401)
            # Only HMAC without Unipile-Auth -> 401 (no downgrade)
            self.assertEqual(
                post_raw(
                    "127.0.0.1",
                    port,
                    "/webhooks/unipile",
                    raw,
                    {"unipile-signature": sign(HMAC_SECRET, raw)},
                )[0],
                401,
            )
            # Expired HMAC timestamp -> 401
            self.assertEqual(
                post_raw(
                    "127.0.0.1",
                    port,
                    "/webhooks/unipile",
                    raw,
                    {
                        "unipile-signature": sign(HMAC_SECRET, raw, ts=time.time() - 600),
                        "Unipile-Auth": AUTH_TOKEN,
                    },
                )[0],
                401,
            )
            # Valid HMAC + Unipile-Auth -> 200 unmatched (unipile_accounts table absent)
            headers = {
                "unipile-signature": sign(HMAC_SECRET, raw),
                "Unipile-Auth": AUTH_TOKEN,
            }
            status, body = post_raw("127.0.0.1", port, "/webhooks/unipile", raw, headers)
            self.assertEqual(status, 200, body)
            self.assertEqual(json.loads(body), {"ok": True, "outcome": "unmatched"})

            # Retry of same event -> 200 duplicate
            status, body = post_raw("127.0.0.1", port, "/webhooks/unipile", raw, headers)
            self.assertEqual(status, 200, body)
            self.assertEqual(json.loads(body), {"ok": True, "outcome": "duplicate"})

            # MCP reply_list on this configured server reports ingestion == "unipile"
            req = {
                "jsonrpc": "2.0",
                "id": str(uuid4()),
                "method": "tools/call",
                "params": {"name": "reply_list", "arguments": {}},
            }
            conn = HTTPConnection("127.0.0.1", port, timeout=10)
            try:
                conn.request(
                    "POST",
                    "/mcp",
                    json.dumps(req).encode(),
                    {
                        "Authorization": "Bearer " + self.agent,
                        "Content-Type": "application/json",
                        "Accept": "application/json, text/event-stream",
                        "MCP-Protocol-Version": integration.PROTOCOL,
                    },
                )
                resp = conn.getresponse()
                self.assertEqual(resp.status, 200)
                data = json.loads(resp.read())["result"]["structuredContent"]
                self.assertEqual(data["ingestion"], "unipile")
            finally:
                conn.close()
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            if proc.stderr is not None:
                proc.stderr.close()


def load_tests(loader, _tests, _pattern):
    return unittest.TestSuite(
        InboundWebhookHTTP(n) for n in vars(InboundWebhookHTTP) if n.startswith("test_")
    )


if __name__ == "__main__":
    unittest.main(verbosity=2)
