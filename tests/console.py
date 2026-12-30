"""Black-box console API and MCP state parity tests.

Run against the same disposable local server as tests/integration.py.
"""

import json
import os
import unittest
from http.client import HTTPConnection

import integration
from integration import uid

DUE = "2031-03-04T10:00:00Z"


class ConsoleApi(integration.Comet):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.second = os.environ["COMET_SECOND_AGENT"]

    def raw_get(self, path, token=None):
        headers = {}
        if token:
            headers["Authorization"] = "Bearer " + token
        conn = HTTPConnection(self.host, self.port, timeout=15)
        try:
            conn.request("GET", path, None, headers)
            resp = conn.getresponse()
            return resp.status, dict(resp.getheaders()), resp.read()
        finally:
            conn.close()

    def console_state(self, token=None, status=200):
        return self.http("/api/console/state", token or self.human, status=status)

    def console_post(self, path, payload, *, key=None, token=None, status=200):
        return self.http(path, token or self.human, payload, key=key or uid(), status=status)

    def test_console_assets_and_auth_boundaries(self):
        status, headers, html = self.raw_get("/")
        self.assertEqual(status, 200)
        self.assertIn(b"Owner console", html)
        self.assertIn(b"id=\"shell\"", html)
        csp = {k.lower(): v for k, v in headers.items()}.get("content-security-policy", "")
        self.assertIn("font-src 'self' data:", csp)

        status, _, css = self.raw_get("/app.css")
        self.assertEqual(status, 200)
        self.assertIn(b"Public Sans", css)

        status, _, js = self.raw_get("/app.js")
        self.assertEqual(status, 200)
        self.assertIn(b"/api/console/state", js)

        # Auth boundaries on all console endpoints
        self.http("/api/console/state", None, status=401)
        self.http("/api/console/state", self.agent, status=403)
        self.console_post("/api/console/revision", {"kind": "action", "id": uid(), "feedback": "x"}, token=self.agent, status=403)
        self.console_post("/api/console/edition-decide", {"id": uid(), "approve": True}, token=self.agent, status=403)

        state = self.console_state()
        self.assertFalse(state["simulation"]["external_delivery"])
        self.assertEqual(state["simulation"]["live_senders"], 0)
        self.assertEqual(state["simulation"]["reply_ingestion"], "not_connected")

    def test_console_inbox_revisions_editions_and_plans_match_mcp(self):
        c1, c2 = self.person(), self.person()
        self.command("inbound_record", {"contact_id": c1["id"], "body": "Please send the onboarding guide."})
        c1 = self.current_contact(c1)

        # One-off draft revised in console -> MCP immediately reflects rejected + feedback event
        draft = self.message(c1)
        state = self.console_state()
        prompt = next(p for p in state["prompts"] if p["contact_id"] == c1["id"])
        self.assertEqual(prompt["latest_reply"]["body"], "Please send the onboarding guide.")

        rev = self.console_post("/api/console/revision", {
            "kind": "action", "id": draft["id"], "feedback": "Mention Tuesday call option."
        })
        self.assertEqual(rev["status"], "rejected")
        self.assertEqual(self.call("message_status", {"id": draft["id"]})["status"], "rejected")
        ctx = self.call("contact_context", {"id": c1["id"]})
        self.assertTrue(any(
            e["kind"] == "message.revision_requested" and e["detail"]["feedback"] == "Mention Tuesday call option."
            for e in ctx["events"]
        ))

        # Newsletter edition approved via console -> MCP newsletter_status matches
        topic = "notes-" + uid()[:8]
        for c in (c1, c2):
            self.command("subscription_set", {
                "contact_id": c["id"], "topic": topic, "subscribed": True, "evidence": "Verified opt-in"
            })
        self.addCleanup(self.command, "agent_set", {
            "id": self.agent_id, "enabled": True, "can_write": True, "can_publish": False, "send_mode": "review"
        })
        self.command("agent_set", {
            "id": self.agent_id, "enabled": True, "can_write": True, "can_publish": True, "send_mode": "review"
        })
        ed = self.mutate("newsletter_publish", {
            "topic": topic, "subject": "Spring notes", "body": "Hello subscribers.", "max_recipients": 10
        })
        decided = self.console_post("/api/console/edition-decide", {"id": ed["id"], "approve": True})
        self.assertEqual((decided["updated"], decided["skipped"]), (2, 0))
        st = self.call("newsletter_status", {"id": ed["id"]})
        self.assertEqual((st["pending"], st["simulated"]), (0, 2))

        # Campaign + plan pause/owner-hold + revision -> MCP matches
        sender = self.command("sender_save", {
            "name": "Desk", "channel": "email", "address": uid() + "@example.invalid"
        })
        unipile = self.command("sender_save", {
            "name": "Unipile LinkedIn", "channel": "linkedin", "address": "fictional-" + uid()[:8],
            "provider": "unipile", "credential_ref": "env:UNIPILE_KEY", "enabled": False
        })
        aud = self.mutate("audience_save", {"name": "Console pilot", "contact_ids": [c1["id"]]})
        camp = self.mutate("campaign_save", {
            "name": "Console campaign", "audience_id": aud["id"], "brief": "Warm check-in", "status": "active"
        })
        plan = self.mutate("plan_save", {
            "campaign_id": camp["id"], "contact_id": c1["id"], "contact_version": c1["version"],
            "touches": [{"channel": "email", "sender_id": sender["id"], "subject": "Check in", "body": "Hi", "due_at": DUE}]
        })
        # Owner pause reflected in both console state and MCP
        paused = self.command("plan_save", {"id": plan["id"], "version": plan["version"], "status": "paused"})
        self.assertTrue(self.call("plan_get", {"id": plan["id"]})["owner_hold"])
        # Owner revision request closes plan v2 as rejected with feedback
        plan_rev = self.console_post("/api/console/revision", {
            "kind": "plan", "id": plan["id"], "version": paused["version"], "feedback": "Wait until next week."
        })
        self.assertEqual(plan_rev["approval"], "rejected")
        self.assertEqual(self.call("plan_get", {"id": plan["id"]})["approval"], "rejected")

        # Console state shows Unipile disabled sender with env ref while MCP hides credential_ref
        state = self.console_state()
        uni_row = next(s for s in state["senders"] if s["id"] == unipile["id"])
        self.assertEqual((uni_row["provider"], uni_row["availability"], uni_row["credential_ref"]),
                         ("unipile", "disabled", "env:UNIPILE_KEY"))
        mcp_senders = self.call("sender_list")
        self.assertNotIn("UNIPILE_KEY", json.dumps(mcp_senders))

        # Other workspace sees nothing
        self.assertNotIn(plan["id"], json.dumps(self.console_state(self.other_human)))

        # On-demand contact endpoint enforces owner auth and workspace isolation
        self.http(f"/api/console/contact/{c1['id']}", None, status=401)
        self.http(f"/api/console/contact/{c1['id']}", self.agent, status=403)
        self.http(f"/api/console/contact/{c1['id']}", self.other_human, status=400)
        detail = self.http(f"/api/console/contact/{c1['id']}", self.human)
        self.assertEqual(detail["contact"]["id"], c1["id"])
        self.assertEqual(detail["prompt"]["latest_reply"]["body"], "Please send the onboarding guide.")

    def test_delivery_issues_daily_limit_and_unipile_owner_bindings(self):
        # Simulation sender with custom daily_limit persists across console state and MCP sender_list
        sim = self.command("sender_save", {
            "name": "Paced Desk", "channel": "email", "address": uid() + "@example.invalid", "daily_limit": 18
        })
        self.assertEqual(sim["daily_limit"], 18)
        sim_v2 = self.command("sender_save", {"id": sim["id"], "version": sim["version"], "daily_limit": 24})
        self.assertEqual(sim_v2["daily_limit"], 24)

        # Unipile sender stays disabled, refuses raw secrets and live enablement
        self.http("/api/command", self.human, {
            "name": "sender_save",
            "arguments": {
                "name": "Live Attempt", "channel": "email", "address": uid() + "@example.invalid",
                "provider": "unipile", "credential_ref": "env:UNIPILE_BLOCKED", "enabled": True
            }
        }, key=uid(), status=400)
        self.http("/api/command", self.human, {
            "name": "sender_save",
            "arguments": {
                "name": "Raw Secret", "channel": "email", "address": uid() + "@example.invalid",
                "provider": "unipile", "credential_ref": "sk_live_not_allowed", "enabled": False
            }
        }, key=uid(), status=400)

        uni = self.command("sender_save", {
            "name": "Unipile Mail", "channel": "email", "address": uid() + "@example.invalid",
            "provider": "unipile", "credential_ref": "env:UNIPILE_CONSOLE_MAIL", "enabled": False, "daily_limit": 40
        })

        # Console snapshot includes delivery_issues array, daily_limit, and Unipile readiness (zero provider HTTP)
        state = self.console_state()
        self.assertIsInstance(state["delivery_issues"], list)
        sim_row = next(s for s in state["senders"] if s["id"] == sim["id"])
        self.assertEqual(sim_row["daily_limit"], 24)
        uni_row = next(s for s in state["senders"] if s["id"] == uni["id"])
        self.assertEqual(uni_row["daily_limit"], 40)
        self.assertEqual(uni_row["readiness"]["connection_status"], "not_connected")
        self.assertFalse(uni_row["readiness"]["ready_for_delivery"])
        self.assertIn("live_providers_disabled", uni_row["readiness"]["blockers"])
        self.assertIn("account_not_connected", uni_row["readiness"]["blockers"])

        # Integrated Unipile owner read commands work for owner and are denied to agents / absent from MCP
        listed = self.http("/api/command", self.human, {
            "name": "unipile_account_list", "arguments": {"limit": 50}
        })
        self.assertFalse(listed["external_delivery"])
        entry = next(a for a in listed["accounts"] if a["sender_id"] == uni["id"])
        self.assertIsNone(entry["account"])
        self.assertEqual(entry["readiness"]["connection_status"], "not_connected")

        detail = self.http("/api/command", self.human, {
            "name": "unipile_account_get", "arguments": {"sender_id": uni["id"]}
        })
        self.assertEqual(detail["credential_ref"], "env:UNIPILE_CONSOLE_MAIL")
        self.assertEqual(detail["recent_sessions"], [])
        self.assertIn("bulk_newsletter_broadcast", [u["action"] for u in detail["readiness"]["unsupported_actions"]])

        # Agent token rejected on /api/command and Unipile/delivery_resolve absent from MCP tools/list
        self.http("/api/command", self.agent, {
            "name": "unipile_account_list", "arguments": {}
        }, status=403)
        mcp_tools = {t["name"] for t in self.rpc("tools/list", {})["tools"]}
        for owner_only in ("delivery_resolve", "unipile_account_list", "unipile_account_get",
                           "unipile_connect_start", "unipile_reconnect_start",
                           "unipile_account_sync", "unipile_account_disconnect"):
            self.assertNotIn(owner_only, mcp_tools)
        self.assertIn("delivery_issues", mcp_tools)
        self.assertIn("delivery_check", mcp_tools)

        # MCP sender_list preserves daily_limit + readiness without leaking credential_ref
        mcp_senders = self.call("sender_list")
        mcp_sim = next(s for s in mcp_senders["senders"] if s["id"] == sim["id"])
        self.assertEqual(mcp_sim["daily_limit"], 24)
        mcp_uni = next(s for s in mcp_senders["senders"] if s["id"] == uni["id"])
        self.assertEqual(mcp_uni["daily_limit"], 40)
        self.assertEqual(mcp_uni["connection_status"], "not_connected")
        self.assertNotIn("UNIPILE_CONSOLE_MAIL", json.dumps(mcp_senders))


def load_tests(loader, _tests, _pattern):
    return unittest.TestSuite(ConsoleApi(n) for n in vars(ConsoleApi) if n.startswith("test_"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
