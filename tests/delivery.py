"""Delivery by real server processes that are killed, stopped and run side by side.

Run by scripts/test.sh after its own server has stopped. Takes about two minutes, mostly waiting for a lease to end.
A dispatch claim precedes provider handoff. Verify the simulated provider ledger separately.
"""

import os
import re
import signal
import subprocess
import tempfile
import time
import unittest
import uuid
from datetime import datetime, timezone
from http.client import HTTPConnection
from urllib.parse import parse_qs, unquote, urlsplit

import integration
from integration import uid


def listening_port(log):
    match = re.search(rb"(?m)^Harksome listening on http://127\.0\.0\.1:(\d+) ", log)
    if not match:
        return None
    port = int(match[1])
    return port if 1 <= port <= 65535 else None


class Delivery(integration.Comet):
    def setUp(self):
        self.running = {}
        self.addCleanup(lambda: [self.end(p, signal.SIGKILL) for p in list(self.running)])

    def start(self):
        # Let the kernel assign each port at bind time, including after a crash.
        # Read the child's actual listener without moving its log write offset.
        with tempfile.TemporaryFile() as log:
            child = subprocess.Popen([os.environ["COMET_BIN"], "serve"], stderr=log,
                                     env={**os.environ, "COMET_PORT": "0"})
            try:
                for _ in range(100):
                    self.assertIsNone(child.poll(), "Comet exited during startup")
                    port = listening_port(os.pread(log.fileno(), 8192, 0))
                    if port:
                        conn = HTTPConnection("127.0.0.1", port, timeout=5)
                        try:
                            conn.request("GET", "/health")
                            if conn.getresponse().status == 200:
                                self.running[port] = child
                                self.port = port
                                return port
                        except OSError:
                            pass
                        finally:
                            conn.close()
                    time.sleep(0.1)
                self.fail("The server did not start")
            finally:
                if child not in self.running.values():
                    child.kill()
                    child.wait(timeout=5)

    def end(self, port, how):
        """Stop a server and return its exit code and how long it took."""
        process, began = self.running.pop(port), time.monotonic()
        process.send_signal(how)
        return process.wait(timeout=40), time.monotonic() - began

    def outreach(self, mode):
        """One approved message, due now, to a person whose address chooses the provider's behavior."""
        person = self.mutate("contact_create", {"name": "Robin", "email": f"{uid()}+sim-{mode}@example.invalid"})
        sender = self.command("sender_save", {"name": "Desk", "channel": "email", "address": uid() + "@example.invalid"})
        audience = self.mutate("audience_save", {"name": "Pilot", "contact_ids": [person["id"]]})
        campaign = self.mutate("campaign_save", {"name": "Spring", "audience_id": audience["id"], "status": "active"})
        plan = self.mutate("plan_save", {
            "campaign_id": campaign["id"], "contact_id": person["id"], "contact_version": 1,
            "touches": [{"channel": "email", "sender_id": sender["id"], "subject": "Question", "body": "Hello",
                         "due_at": datetime.now(timezone.utc).isoformat()}]})
        self.command("plan_decide", {"id": plan["id"], "version": 1, "approve": True})
        return plan["id"]

    def until(self, plan, wanted, seconds):
        """Wait for one delivery row that satisfies wanted."""
        rows, end = [], time.monotonic() + seconds
        while time.monotonic() < end:
            rows = self.call("delivery_history", {"plan_id": plan})["deliveries"]
            self.assertLessEqual(len(rows), 1)
            if rows and wanted(rows[0]):
                return rows[0]
            time.sleep(0.2)
        self.fail(f"Not reached in {seconds} s: {rows}")

    def provider_receipt(self, touch):
        """Read the committed simulated provider receipt independently of the worker."""
        url = urlsplit(os.environ["DATABASE_URL"])
        params = parse_qs(url.query)
        env = dict(os.environ, PGDATABASE=unquote(url.path.lstrip("/")))
        for key, value in (("host", url.hostname), ("port", url.port), ("user", url.username),
                           ("password", url.password), ("sslmode", None)):
            setting = params.get(key, [None])[0] or (unquote(str(value)) if value else None)
            if setting:
                env["PG" + key.upper()] = setting
        result = subprocess.run(
            ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-v", f"touch={uuid.UUID(touch)}"],
            env=env,
            input="SELECT calls, sent, state FROM simulated_messages WHERE key=:'touch'::uuid;",
            text=True, capture_output=True, timeout=5, check=True)
        return result.stdout.strip()

    def wait_for_handoff(self, plan):
        # dispatching can be visible before the worker reaches the provider.
        # A crash in that gap legitimately requires another claim on restart.
        row = self.until(plan, lambda x: x["status"] == "dispatching", 15)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            receipt = self.provider_receipt(row["touch_id"])
            if receipt:
                self.assertEqual(receipt, "1|1|accepted")
                return
            time.sleep(0.05)
        self.fail("No provider handoff before crash simulation")

    def test_killed_overlapping_and_terminated_servers(self):
        a = self.start()
        lost = self.outreach("hang")
        self.wait_for_handoff(lost)
        # The provider has the message, but this process never learns that.
        self.end(a, signal.SIGKILL)
        b = self.start()
        c = self.start()
        plans = [self.outreach("ok") for _ in range(6)]
        for plan in plans:
            row = self.until(plan, lambda x: x["status"] == "simulated", 70)
            self.assertEqual((row["attempts"], row["provider"]), (1, "simulation"))
        # An idle server leaves at once. The lost message's lease runs out meanwhile.
        self.port = b
        code, took = self.end(c, signal.SIGTERM)
        self.assertEqual(code, 0)
        self.assertLess(took, 5)
        # One that is sending finishes that message and records what it knows before it leaves.
        held = self.outreach("hang")
        self.wait_for_handoff(held)
        code, took = self.end(b, signal.SIGTERM)
        self.assertEqual(code, 0)
        self.assertLess(took, 26)
        self.start()
        row = self.until(held, lambda x: x["reason"] is not None or x["status"] == "simulated", 1)
        self.assertEqual(row["attempts"], 1)
        for plan in (lost, held):
            row = self.until(plan, lambda x: x["status"] == "simulated", 80)
            self.assertEqual(row["attempts"], 1)
            self.assertEqual(self.provider_receipt(row["touch_id"]), "1|1|accepted")
        # The next turn completes the plans.
        time.sleep(11)
        for plan in [lost, held, *plans]:
            self.assertEqual(self.call("plan_get", {"id": plan})["status"], "completed")


def load_tests(loader, _tests, _pattern):
    """Only the test written here. integration.py runs the inherited ones."""
    return unittest.TestSuite([Delivery("test_killed_overlapping_and_terminated_servers")])


if __name__ == "__main__":
    unittest.main(verbosity=2)
