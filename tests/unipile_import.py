"""Exercise V2 account imports against a local API with no real keys or messages."""
import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit

import integration

MAIL = "owner@example.invalid"
ACCOUNT = "acc_" + "a" * 26
DATA = {"object": "Account", "provider": "google", "id": ACCOUNT,
        "application_id": "app_" + "b" * 26, "account_scope_id": "scope_" + "c" * 26,
        "name": MAIL, "user_id": MAIL, "status": "running", "is_locked": False,
        "created_at": "2026-12-01T12:00:00Z", "metadata": {"products_connection_status": {"gmail": "running"}}}


class Mock(BaseHTTPRequestHandler):
    identity = MAIL

    def log_message(self, *args):
        pass

    def do_GET(self):
        assert self.headers["X-API-KEY"] == "fictional-key-for-tests"
        path = urlsplit(self.path).path.rstrip("/")
        if path == "/v2/accounts":
            response = {"object": "AccountList", "data": [DATA], "has_more": False}
        elif path == "/v2/accounts/" + ACCOUNT:
            response = {**DATA, "user_id": self.identity}
        else:
            self.send_error(404)
            return
        body = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def verify(mock):
    binary = os.environ["COMET_BIN"]
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COMET_", "UNIPILE_", "RAILWAY_"))}
    ws = json.loads(subprocess.check_output([binary, "init", "V2 import test"], env=env))
    env.update(COMET_PORT="0", COMET_UNIPILE_V2="1", COMET_UNIPILE_SIMULATED_LOOPBACK="1",
               UNIPILE_TEST_DSN=f"http://127.0.0.1:{mock.server_port}",
               UNIPILE_TEST_API_KEY="fictional-key-for-tests",
               COMET_UNIPILE_WORKSPACE_ALLOWLIST=json.dumps({ws["workspace_id"]: ["env:UNIPILE_TEST"]}))
    with tempfile.TemporaryFile() as log:
        proc = subprocess.Popen([binary, "serve"], env=env, stderr=log)
        try:
            for _ in range(100):
                lines = os.pread(log.fileno(), 8192, 0).splitlines()
                urls = [l.split()[3].decode() for l in lines if l.startswith(b"Harksome listening on http://127.0.0.1:")]
                if urls:
                    break
                assert proc.poll() is None, "Test server failed during startup"
                time.sleep(0.1)
            assert urls, "No local listener"
            os.environ.update(COMET_URL=urls[0], COMET_HUMAN=ws["human_token"],
                              COMET_AGENT=ws["agent_token"], COMET_OTHER_AGENT="", COMET_OTHER_HUMAN="")
            c = integration.Comet()
            c.setUpClass()
            snd = c.command("sender_save", {"channel": "email", "name": "Test", "address": MAIL,
                                           "provider": "unipile", "enabled": False, "credential_ref": "env:UNIPILE_TEST"})
            args = {"sender_id": snd["id"]}
            cmd = "unipile_account_import"
            c.command(cmd, args, token=c.agent, status=403)
            c.command(cmd, {**args, "provider_account_id": ACCOUNT}, status=400)
            for action in ["unipile_connect_start", "unipile_reconnect_start"]:
                c.command(action, args, status=400)
            Mock.identity = "wrong@example.invalid"
            c.command(cmd, args, status=400)
            Mock.identity = MAIL
            result = c.command(cmd, args, key="link-account")
            assert result["status"] == "ok" and result["enabled"] is False
            assert c.command(cmd, args, key="link-account") == result
            c.command(cmd, args, status=400)
            info = c.call("sender_list")
            item = next(s for s in info["senders"] if s["id"] == snd["id"])
            assert item["account_ready"] and not item["ready_for_delivery"]
            assert not info["external_delivery"] and ACCOUNT not in json.dumps(info)
            c.command("unipile_account_disconnect", {**args, "revoke_remote": True}, status=400)
            print("PASS scoped V2 import, identity mismatch, idempotency, owner access and remote revocation refusal")
        finally:
            proc.terminate()
            proc.wait(timeout=30)


if __name__ == "__main__":
    with HTTPServer(("127.0.0.1", 0), Mock) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(server)
        finally:
            server.shutdown()
