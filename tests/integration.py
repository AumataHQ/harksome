"""Black-box checks for two freshly initialized, disposable Comet workspaces.

Use only a loopback simulation server. These tests write fictional records, make
simulated sends and change the first agent's permissions. No Python dependencies.
"""

import json
import os
import unittest
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from http.client import HTTPConnection
from threading import Barrier
from urllib.parse import urlsplit
from uuid import uuid4


PROTOCOL = "2025-11-25"


def uid():
    return str(uuid4())


class Comet(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        url = urlsplit(os.environ["COMET_URL"])
        if (url.scheme != "http" or url.hostname not in {"127.0.0.1", "::1", "localhost"}
                or url.path not in {"", "/"} or url.username or url.query or url.fragment):
            raise ValueError("Use a local HTTP simulation server")
        cls.host, cls.port = url.hostname, url.port
        cls.human = os.environ["COMET_HUMAN"]
        cls.agent = os.environ["COMET_AGENT"]
        cls.other_human = os.environ["COMET_OTHER_HUMAN"]
        cls.other_agent = os.environ["COMET_OTHER_AGENT"]

    def http(self, path, token, payload=None, *, key=None, status=200):
        headers = {"Accept": "application/json, text/event-stream"}
        if token:
            headers["Authorization"] = "Bearer " + token
        if key:
            headers["Idempotency-Key"] = key
        if path == "/mcp":
            headers["MCP-Protocol-Version"] = PROTOCOL
        body = None
        if payload is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(payload).encode()
        conn = HTTPConnection(self.host, self.port, timeout=15)
        try:
            conn.request("GET" if body is None else "POST", path, body, headers)
            response = conn.getresponse()
            self.assertEqual(response.status, status, f"{path} returned HTTP {response.status}")
            if status != 200:
                return None
            if response.getheader("Content-Type", "").startswith("text/event-stream"):
                for line in response:
                    if line.startswith(b"data:") and line[5:].strip():
                        msg = json.loads(line[5:])
                        if msg.get("id") == payload["id"]:
                            return msg
                self.fail("SSE stream ended without a matching response")
            return json.loads(response.read())
        finally:
            conn.close()

    def rpc(self, method, params, *, token=None, status=200):
        request = {"jsonrpc": "2.0", "id": uid(), "method": method, "params": params}
        msg = self.http("/mcp", token or self.agent, request, status=status)
        if status != 200:
            return None
        self.assertEqual(msg["id"], request["id"])
        self.assertNotIn("error", msg)
        return msg["result"]

    def call(self, name, args=None, *, token=None, error=False):
        result = self.rpc("tools/call", {"name": name, "arguments": args or {}}, token=token)
        self.assertEqual(bool(result.get("isError")), error, f"{name} returned {result}")
        if not error:
            return result["structuredContent"]

    def mutate(self, name, args, *, key=None, **kwargs):
        return self.call(name, {**args, "request_id": key or uid()}, **kwargs)

    def command(self, name, args, *, key=None, token=None, status=200):
        return self.http("/api/command", token or self.human,
                         {"name": name, "arguments": args}, key=key or uid(), status=status)

    def overview(self, token=None):
        return self.http("/api/overview", token or self.human)

    def setUp(self):
        identity = self.call("identity")
        self.assertFalse(identity["external_delivery"], "Only run against a simulation server")
        other = self.call("identity", token=self.other_agent)
        self.assertFalse(other["external_delivery"])
        self.assertNotEqual(identity["workspace_id"], other["workspace_id"])
        self.agent_id = identity["id"]
        self.assertIn(self.agent_id, [a["id"] for a in self.overview()["agents"]])
        self.assertIn(other["id"], [a["id"] for a in self.overview(self.other_human)["agents"]])

    def test_local_provider_permissions_and_free_previews(self):
        # No service credentials are needed to inspect the tool catalog.
        names = {t["name"] for t in self.rpc("tools/list", {})["tools"]}
        self.assertTrue({"credit_summary", "ai_quote", "ai_list", "ai_run", "ai_cancel",
                         "intelligence_get", "intelligence_quote", "intelligence_run",
                         "intelligence_stop", "signal_list", "signal_feed", "prospect_list",
                         "fit_get", "linkedin_activity"} <= names)
        self.assertTrue(names.isdisjoint({"credit_settings", "fit_save", "credit_checkout"}))
        contact = self.person()["id"]
        wallet = self.call("credit_summary")
        self.assertTrue(wallet["byok"])
        self.assertFalse(wallet["can_manage"])
        self.assertFalse(wallet["ai_enabled"] or wallet["enrichment_enabled"])
        for prefix, payload in (("ai", {"action": "draft", "objective": "Summarize a fictional project"}),
                                ("intelligence", {"action": "research"})):
            args = {**payload, "contact_id": contact}
            q = self.call(prefix + "_quote", args)
            self.assertFalse(q["available"])
            self.assertEqual(q["credits"], 0)
            self.mutate(prefix + "_run", {**args, "quote_id": q["quote_id"], "max_credits": 0}, error=True)
            self.call(prefix + "_quote", args, token=self.other_agent, error=True)
        self.assertEqual(self.call("ai_list")["items"], [])
        self.assertEqual(self.call("credit_summary")["history"], wallet["history"])
        self.assertEqual(self.call("signal_list", {"contact_id": contact})["items"], [])
        self.call("intelligence_get", {"contact_id": contact}, token=self.other_agent, error=True)
        self.assertTrue(self.command("credit_summary", {})["can_manage"])
        self.command("fit_save", {"keywords": ["Design", "Design", "Testing"]})
        self.assertEqual(self.call("fit_get")["keywords"], ["design", "testing"])
        self.assertEqual(self.call("fit_get", token=self.other_agent)["keywords"], [])
        self.command("fit_save", {"keywords": []})

    def person(self):
        return self.mutate("contact_create", {
            "name": "Robin " + uid()[:8], "email": uid() + "@example.invalid",
            "company": "Fictional Studio", "notes": "Simulation fixture",
        })

    def message(self, contact, **kwargs):
        return self.mutate("message_send", {
            "contact_id": contact["id"], "version": contact["version"],
            "subject": "Project question", "body": "Which date works for a call?",
        }, **kwargs)

    def policy(self, mode="review", enabled=True, write=True):
        self.command("agent_set", {"id": self.agent_id, "enabled": enabled,
                                  "can_write": write, "send_mode": mode})

    def test_exact_context(self):
        c = self.person()
        self.mutate("record_save", {"kind":"deal", "title":"Intro", "contact_ids":[c["id"]]})
        by_id = self.call("contact_context", {"id":c["id"]})
        by_email = self.call("contact_context", {"email":" "+c["email"].upper()+" "})
        self.assertEqual(by_id,by_email)
        self.assertEqual(by_email["records"][0]["title"],"Intro")
        self.call("contact_context", {"email":c["email"]}, token=self.other_agent,error=True)
        self.call("contact_context", {"id":c["id"],"email":c["email"]},error=True)
        self.call("contact_context", {},error=True)
        self.call("contact_context", {"email":"missing@example.invalid"},error=True)

    def test_authentication_and_discovery(self):
        self.http("/api/overview", None, status=401)
        self.http("/api/overview", self.agent, status=403)
        self.command("approval_decide", {"id": uid(), "approve": True}, token=self.agent, status=403)
        self.rpc("tools/list", {}, token=uid(), status=401)
        self.rpc("tools/list", {}, token=self.human, status=403)
        init = self.rpc("initialize", {"protocolVersion": PROTOCOL, "capabilities": {},
                                       "clientInfo": {"name": "comet-test", "version": "1"}})
        self.assertEqual(init["protocolVersion"], PROTOCOL)
        self.assertIn("tools", init["capabilities"])
        tools = self.rpc("tools/list", {})["tools"]
        names = {t["name"] for t in tools}
        self.assertTrue({"contact_create", "contact_update", "contact_context", "message_send",
                         "goal_save", "wake_schedule", "wake_claim", "wake_complete",
                         "contact_search", "events_since"} <= names)
        self.assertFalse({"agent_set", "approval_decide"} & names)

    def test_concurrent_duplicates_and_changed_payload(self):
        contact = self.person()
        key = uid()
        barrier = Barrier(6)

        def submit(_):
            barrier.wait(timeout=10)
            return self.message(contact, key=key)

        with ThreadPoolExecutor(max_workers=6) as pool:
            results = list(pool.map(submit, range(6)))
        self.assertEqual(len({result["id"] for result in results}), 1)
        self.assertEqual(results[0]["status"], "pending")
        self.mutate("message_send", {
            "contact_id": contact["id"], "version": contact["version"],
            "subject": "Changed", "body": "This payload must be rejected.",
        }, key=key, error=True)
        context = self.call("contact_context", {"id": contact["id"]})
        self.assertEqual([a["id"] for a in context["actions"]], [results[0]["id"]])

    def test_contact_versions_context_and_cursor(self):
        contact = self.person()
        args = {"id": contact["id"], "version": contact["version"]}
        change = self.mutate("contact_update", {**args, "notes": "New evidence"})
        self.assertGreater(change["version"], contact["version"])
        self.mutate("contact_update", {**args, "notes": "Stale edit"}, error=True)
        self.message(contact, error=True)
        context = self.call("contact_context", {"id": contact["id"]})
        self.assertEqual(context["contact"]["notes"], "New evidence")
        self.assertGreaterEqual(len(context["events"]), 2)
        self.assertFalse(context["actions"])
        found = self.call("contact_search", {"query": contact["email"]})["contacts"]
        self.assertEqual([row["id"] for row in found], [contact["id"]])
        cursor = self.overview()["events"][0]["id"]
        newer = self.person()
        delta = self.call("events_since", {"after": cursor})["events"]
        self.assertTrue(all(e["id"] > cursor for e in delta))
        self.assertIn(newer["id"], [e["contact_id"] for e in delta])

    def test_review_approve_replay_and_reject(self):
        for approve, expected in [(True, "simulated"), (False, "rejected")]:
            pending = self.message(self.person())
            self.assertEqual(pending["status"], "pending")
            args = {"id": pending["id"], "approve": approve}
            key = uid()
            first = self.command("approval_decide", args, key=key)
            self.assertEqual(self.command("approval_decide", args, key=key), first)
            self.command("approval_decide", {**args, "approve": not approve}, status=400)
            rows = [a["status"] for a in self.overview()["actions"] if a["id"] == pending["id"]]
            self.assertEqual(rows, [expected])

    def test_workspace_isolation(self):
        contact = self.person()
        ref = {"id": contact["id"]}
        pending = self.message(contact)
        self.call("contact_context", ref, token=self.other_agent, error=True)
        self.mutate("contact_update", {**ref, "version": contact["version"], "notes": "Foreign"},
                    token=self.other_agent, error=True)
        self.message(contact, token=self.other_agent, error=True)
        self.command("approval_decide", {"id": pending["id"], "approve": True},
                     token=self.other_human, status=400)
        found = self.call("contact_search", {"query": contact["email"]}, token=self.other_agent)
        self.assertEqual(found["contacts"], [])
        other = self.overview(self.other_human)
        self.assertNotIn(contact["id"], json.dumps(other))
        self.assertNotIn(pending["id"], json.dumps(other))
        self.assertEqual(self.call("contact_context", ref)["actions"][0]["status"], "pending")

    def test_permissions_and_revocation(self):
        contact = self.person()
        self.addCleanup(self.policy)
        self.policy("allow")
        self.assertEqual(self.message(contact)["status"], "simulated")
        self.policy("deny", write=False)
        self.message(self.current_contact(contact), error=True)
        self.mutate("contact_create", {"name": "Read only", "email": uid() + "@example.invalid"},
                    error=True)
        self.policy(enabled=False)
        self.rpc("tools/list", {}, status=401)
        self.policy()
        self.rpc("tools/list", {})

    def current_contact(self, contact):
        return self.call("contact_context", {"id": contact["id"]})["contact"]

    def test_suppression_overrides_permission(self):
        contact = self.person()
        args = {"id": contact["id"], "version": contact["version"], "suppressed": True}
        self.command("contact_update", args)
        suppressed = self.current_contact(contact)
        self.assertTrue(suppressed["suppressed"])
        self.mutate("contact_update", {**args, "version": suppressed["version"], "suppressed": False},
                    error=True)
        self.message(suppressed, error=True)

    def test_goal_and_durable_wakeup(self):
        title = "Research a new market " + uid()
        goal = self.mutate("goal_save", {"title": title, "notes": "No prescribed sequence"})
        self.assertIn(goal["id"], [g["id"] for g in self.overview()["goals"]])
        self.assertNotIn(title, json.dumps(self.overview(self.other_human)))
        now = datetime.now(timezone.utc)
        wake = self.mutate("wake_schedule", {"due_at": (now - timedelta(seconds=1)).isoformat(),
                                             "reason": title})
        future = self.mutate("wake_schedule", {"due_at": (now + timedelta(days=1)).isoformat(),
                                               "reason": "Consider new information later"})
        self.assertNotIn(wake["id"], json.dumps(self.mutate("wake_claim", {}, token=self.other_agent)))
        batch = self.mutate("wake_claim", {})["wakeups"]
        self.assertNotIn(future["id"], [w["id"] for w in batch])
        leased = next(w for w in batch if w["id"] == wake["id"])
        self.assertNotIn(wake["id"], json.dumps(self.mutate("wake_claim", {})))
        self.mutate("wake_complete", {"id": wake["id"], "lease_id": uid()}, error=True)
        self.mutate("wake_complete", {"id": wake["id"], "lease_id": leased["lease_id"]})
        self.assertNotIn(wake["id"], json.dumps(self.mutate("wake_claim", {})))


    def test_inbound_invalidates_pending_and_preserves_evidence(self):
        person = self.person()
        pending = self.message(person)
        self.mutate("memory_add", {"contact_id": person["id"], "category": "observation",
            "text": "Requested a call", "source": "Customer email"})
        self.command("inbound_record", {"contact_id": person["id"], "body": "Actually, next month."})
        self.command("approval_decide", {"id": pending["id"], "approve": True}, status=400)
        self.assertEqual(self.call("message_status", {"id":pending["id"]})["status"],"cancelled")
        self.message(person, error=True)
        ctx = self.call("contact_context", {"id": person["id"]})
        self.assertIn("message.inbound", [e["kind"] for e in ctx["events"]])
        self.assertIn("Customer email", json.dumps(ctx))

    def test_assigned_goal_version_and_cross_workspace_denial(self):
        goal = self.command("goal_save", {"actor_id":self.agent_id, "title":"Make introductions"})
        other = self.overview(self.other_human)["agents"][0]
        self.command("goal_save", {"actor_id":other["id"], "title":"Wrong workspace"}, status=400)
        change = {"id":goal["id"],"version":goal["version"],"status":"paused"}
        self.assertEqual(self.command("goal_save", change)["status"],"paused")
        self.mutate("goal_save",change,error=True)
        self.assertEqual(self.call("identity")["send_mode"],"review")

    def test_policy_change_cancels_pending(self):
        self.addCleanup(self.policy)
        pending = self.message(self.person())
        self.policy("deny")
        self.command("approval_decide", {"id":pending["id"],"approve":True}, status=400)
        self.assertEqual(self.call("message_status", {"id":pending["id"]})["status"],"cancelled")


    def test_edition_scope_replay_cancellation_and_limit(self):
        c,d = self.person(),self.person()
        topic = uid()
        sub = {"topic":topic,"subscribed":True,"evidence":"Opt-in test"}
        publish = {"topic":topic,"subject":"Monthly digest","body":"Latest news.","max_recipients":2}
        self.mutate("subscription_set", {**sub, "contact_id":c["id"]},error=True)
        self.mutate("newsletter_publish",publish,error=True)
        for who in (c,d):
            self.command("subscription_set", {**sub,"contact_id":who["id"]})
        self.assertEqual(self.call("newsletter_audience", {"topic":topic})["eligible"],2)
        self.assertEqual(self.call("newsletter_audience", {"topic":topic},token=self.other_agent)["eligible"],0)
        self.assertIn(topic,self.call("contact_context",{"id":c["id"]})["contact"]["topics"])
        perm={"id":self.agent_id,"enabled":True,"can_write":True,"send_mode":"review","can_publish":True}
        self.addCleanup(self.command,"agent_set",{**perm,"can_publish":False})
        self.command("agent_set",perm)
        self.mutate("newsletter_publish",{**publish,"max_recipients":1},error=True)
        self.assertEqual(len(self.call("contact_context",{"id":c["id"]})["actions"]),0)
        key=uid()
        edition=self.mutate("newsletter_publish",publish,key=key)
        self.assertEqual(self.mutate("newsletter_publish",publish,key=key),edition)
        self.assertEqual(edition["recipients"],2)
        ref={"id":edition["id"]}
        self.call("newsletter_status",ref,token=self.other_agent,error=True)
        self.mutate("subscription_set",{"contact_id":c["id"],"topic":topic,"subscribed":False})
        self.assertEqual(self.call("newsletter_status",ref)["cancelled"],1)
        other=self.call("contact_context",{"id":d["id"]})["actions"][0]
        self.command("approval_decide",{"id":other["id"],"approve":True})
        self.assertEqual(self.call("newsletter_status",ref)["simulated"],1)
        self.command("contact_update", {"id":d["id"],"version":d["version"],"email":uid()+"@example.invalid"})
        self.assertEqual(self.call("newsletter_audience",{"topic":topic})["eligible"],0)

    def test_suppressed_not_in_edition(self):
        topic=uid()
        c=self.person()
        self.command("subscription_set",{"contact_id":c["id"],"topic":topic,"subscribed":True,"evidence":"Opt-in test"})
        self.command("contact_update",{"id":c["id"],"version":c["version"],"suppressed":True})
        preview=self.call("newsletter_audience",{"topic":topic})
        self.assertEqual((preview["eligible"],preview["excluded_by_suppression"]),(0,1))


if __name__ == "__main__":
    unittest.main(verbosity=2)
