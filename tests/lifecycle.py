"""Outreach lifecycle over MCP with two agents in one workspace and one in another.

Run by scripts/test.sh against the same disposable server as integration.py.
"""

import json
import os
import unittest
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import integration
from integration import uid

DUE = "2031-03-04T10:00:00Z"
STALE = "Record unavailable or version changed. Refresh and retry."


class Lifecycle(integration.Comet):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.second = os.environ["COMET_SECOND_AGENT"]

    def setUp(self):
        super().setUp()
        me = self.call("identity", token=self.second)
        self.assertEqual(me["workspace_id"], self.call("identity")["workspace_id"])
        self.second_id = me["id"]
        self.assertNotEqual(self.second_id, self.agent_id)

    def denied(self, name, args, text, *, token=None):
        """The call fails with exactly this message."""
        result = self.rpc("tools/call", {"name": name, "arguments": args}, token=token)
        self.assertTrue(result.get("isError"), f"{name} returned {result}")
        self.assertEqual(json.loads(result["content"][0]["text"]), {"error": text})

    def change(self, name, row, status, **kwargs):
        return self.mutate(name, {"id": row["id"], "version": row["version"], "status": status}, **kwargs)

    def outreach(self):
        """A person, a simulated sender, an active campaign and the arguments of a plan."""
        person = self.person()
        sender = self.command("sender_save", {"name": "Desk", "channel": "email",
                                              "address": uid() + "@example.invalid"})
        audience = self.mutate("audience_save", {"name": "Pilot", "contact_ids": [person["id"]]})
        campaign = self.mutate("campaign_save", {"name": "Spring", "audience_id": audience["id"],
                                                 "status": "active"})
        draft = {"campaign_id": campaign["id"], "contact_id": person["id"],
                 "contact_version": person["version"],
                 "touches": [{"channel": "email", "sender_id": sender["id"], "subject": "Question",
                              "body": "Hello", "due_at": DUE}]}
        return person, sender, audience, campaign, draft

    def approve(self, plan):
        return self.command("plan_decide", {"id": plan["id"], "version": plan["version"], "approve": True})

    def test_create_preview_schedule_revise_pause_resume_cancel(self):
        person, sender, _, campaign, draft = self.outreach()
        cursor = self.overview()["events"][0]["id"]
        seen = self.call("plan_preview", draft)
        self.assertEqual((seen["saved"], seen["id"]), (False, None))
        self.assertEqual(seen["touches"][0]["recipient"], person["email"])
        self.assertEqual(self.call("plan_list", {"campaign_id": campaign["id"]})["plans"], [])
        plan = self.mutate("plan_save", draft)
        self.assertEqual(self.approve(plan)["approval"], "approved")
        # Pausing keeps the approval. The second identity can resume what the first paused.
        plan = self.change("plan_save", plan, "paused")
        plan = self.change("plan_save", plan, "active", token=self.second)
        self.assertEqual(plan["approval"], "approved")
        touch = {**draft["touches"][0], "body": "Hello again"}
        revised = self.mutate("plan_save", {"id": plan["id"], "version": plan["version"],
                                            "contact_version": person["version"], "touches": [touch]})
        self.assertNotEqual(revised["approval"], "approved")
        self.denied("plan_save", {"request_id": uid(), "id": plan["id"], "version": plan["version"],
                                  "status": "paused"}, STALE)
        self.assertEqual(self.change("plan_save", revised, "cancelled")["status"], "cancelled")
        history = self.call("outreach_history", {"kind": "plan", "id": plan["id"], "limit": 2})
        self.assertEqual([v["version"] for v in history["versions"]], [5, 4])
        senders = {s["id"]: s for s in self.pages("sender_list", "senders", "after_id")}
        self.assertEqual(senders[sender["id"]]["availability"], "simulation_only")
        self.assertEqual(self.call("delivery_history", {"plan_id": plan["id"]})["deliveries"], [])
        # A client that lost its connection resumes from its last cursor without gaps or repeats.
        kinds, last = [], cursor
        while True:
            page = self.call("events_since", {"after": last, "limit": 2}, token=self.second)
            if not page["events"]:
                break
            self.assertTrue(all(e["id"] > last for e in page["events"]))
            kinds += [e["kind"] for e in page["events"]]
            last = page["cursor"]
        self.assertEqual(kinds.count("plan.saved"), 5)

    def pages(self, name, rows, key, args=None):
        found, args = [], {**(args or {}), "limit": 100}
        while True:
            page = self.call(name, args)
            if not page[rows]:
                return found
            found += page[rows]
            args[key] = page[key]

    def test_owner_pause_holds_for_every_agent(self):
        _, _, _, campaign, draft = self.outreach()
        plan = self.mutate("plan_save", draft)
        for name, get, kind, row in [("plan_save", "plan_get", "plan", plan),
                                     ("campaign_save", "campaign_get", "campaign", campaign)]:
            held = self.command(name, {"id": row["id"], "version": row["version"], "status": "paused"})
            self.assertTrue(self.call(get, {"id": row["id"]})["owner_hold"])
            for token in (self.agent, self.second):
                self.denied(name, {"request_id": uid(), "id": row["id"], "version": held["version"],
                                   "status": "active"},
                            f"An owner paused this {kind}. Only an owner can resume it.", token=token)
            back = self.command(name, {"id": row["id"], "version": held["version"], "status": "active"})
            self.assertEqual(back["status"], "active")
            self.assertFalse(self.call(get, {"id": row["id"]})["owner_hold"])

    def test_concurrent_duplicates_create_one_plan(self):
        *_, draft = self.outreach()
        key, barrier = uid(), Barrier(6)

        def submit(_):
            barrier.wait(timeout=10)
            return self.mutate("plan_save", draft, key=key)

        with ThreadPoolExecutor(max_workers=6) as pool:
            results = list(pool.map(submit, range(6)))
        self.assertTrue(all(r == results[0] for r in results))
        self.denied("plan_save", {**draft, "request_id": key, "time_zone": "Europe/Lisbon"},
                    "Idempotency key belongs to a different intent")
        # Keys belong to one identity, so the second agent's identical key is a new intent, which is refused.
        self.denied("plan_save", {**draft, "request_id": key}, "A matching record already exists.",
                    token=self.second)
        found = self.call("plan_list", {"campaign_id": draft["campaign_id"]})["plans"]
        self.assertEqual([p["id"] for p in found], [results[0]["id"]])

    def test_other_workspace_sees_and_changes_nothing(self):
        person, sender, audience, campaign, draft = self.outreach()
        plan = self.mutate("plan_save", draft)
        self.command("inbound_record", {"contact_id": person["id"], "body": "Fictional reply"})
        foreign = self.other_agent
        for name, args in [
            ("contact_reachability", {"contact_id": person["id"]}), ("audience_get", {"id": audience["id"]}),
            ("campaign_get", {"id": campaign["id"]}), ("plan_get", {"id": plan["id"]}),
            ("plan_preview", draft), ("plan_save", {**draft, "request_id": uid()}),
            ("campaign_save", {"request_id": uid(), "id": campaign["id"], "version": 1, "status": "paused"}),
            ("outreach_history", {"kind": "sender", "id": sender["id"]}),
        ]:
            self.denied(name, args, STALE, token=foreign)
        self.denied("agent_admin_set", {"request_id": uid(), "id": self.agent_id, "enabled": False},
                    "An owner has not delegated this agent to you", token=foreign)
        listed = [self.call(n, a, token=foreign) for n, a in [
            ("sender_list", {}), ("audience_list", {}), ("campaign_list", {}), ("plan_list", {}),
            ("agent_list", {}), ("reply_list", {}), ("delivery_history", {}), ("reply_list", {"contact_id": person["id"]}),
            ("subscription_list", {"contact_id": person["id"]}), ("events_since", {})]]
        for private in (person["id"], sender["id"], audience["id"], campaign["id"], plan["id"], self.agent_id):
            self.assertNotIn(private, json.dumps(listed))
        self.command("delegation_set", {"admin_id": self.agent_id, "agent_id": self.call("identity", token=foreign)["id"],
                                        "active": True}, status=400)

    def test_delegation_and_revocation(self):
        def restore():
            for who in (self.agent_id, self.second_id):
                self.command("agent_set", {"id": who, "enabled": True, "can_write": True, "send_mode": "review"})
        self.addCleanup(restore)
        grant = {"admin_id": self.agent_id, "agent_id": self.second_id}
        change = {"id": self.second_id, "send_mode": "deny"}
        self.command("delegation_set", {**grant, "active": True}, token=self.agent, status=403)
        self.mutate("agent_admin_set", change, error=True)
        self.command("delegation_set", {**grant, "active": True})
        self.assertEqual(self.call("identity")["administers"], [self.second_id])
        self.assertEqual(self.mutate("agent_admin_set", change)["send_mode"], "deny")
        self.denied("agent_admin_set", {**change, "request_id": uid(), "send_mode": "allow"},
                    "You cannot grant more send_mode than you hold")
        self.denied("agent_admin_set", {"request_id": uid(), "id": self.agent_id, "send_mode": "allow"},
                    "An agent cannot change its own permissions")
        # Disabling takes effect on the next request of the second identity.
        self.mutate("agent_admin_set", {"id": self.second_id, "enabled": False})
        self.rpc("tools/list", {}, token=self.second, status=401)
        self.mutate("agent_admin_set", {"id": self.second_id, "enabled": True})
        self.rpc("tools/list", {}, token=self.second)
        self.command("delegation_set", {**grant, "active": False})
        self.denied("agent_admin_set", {**change, "request_id": uid()},
                    "An owner has not delegated this agent to you")
        kinds = [e["kind"] for e in self.overview()["events"][:8]]
        self.assertEqual(kinds[0], "agent.delegation_revoked")
        self.assertIn("agent.delegated", kinds)

    def test_outreach_disabled_edition(self):
        contact = self.person()
        topic = "weekly-" + uid()
        self.command("agent_set", {"id": self.agent_id, "enabled": True, "can_write": True,
                                   "send_mode": "review", "can_publish": True})
        self.command("subscription_set", {"contact_id": contact["id"], "topic": topic,
                                           "subscribed": True, "evidence": "Local fixture"})
        edition = {"topic": topic, "subject": "Weekly news", "body": "Hello {{first_name}}",
                   "scheduled_at": DUE, "max_recipients": 1}
        key = uid()
        pending = self.mutate("newsletter_schedule", edition, key=key)
        self.assertEqual(self.mutate("newsletter_schedule", edition, key=key), pending)
        self.assertEqual(pending["status"], "pending_authorization")
        self.assertEqual(pending["recipients"], 1)
        ref = {"id": pending["id"]}
        view = self.http("/api/console/state", self.human)["outreach"]
        self.assertIs(view["resend_ready"], False)
        self.assertNotIn("ses_ready", view)
        entry = next(e for e in view["editions"] if e["id"] == ref["id"])
        self.assertEqual(entry["content_sha256"], pending["content_sha256"])
        self.assertEqual(entry["body_text"], edition["body"])
        self.assertEqual(entry["recipient_count"], 1)
        self.assertNotIn("unsub_token", json.dumps(view))
        self.command("newsletter_authorize", {**ref, "approve": True,
                     "content_sha256": entry["content_sha256"]}, status=400)
        self.call("newsletter_report", ref, token=self.other_agent, error=True)
        report = self.call("newsletter_report", ref)
        self.assertEqual(report["edition"]["status"], "pending_authorization")
        self.assertNotIn("unsub_token", json.dumps(report))
        self.assertEqual(self.mutate("newsletter_cancel", ref)["status"], "cancelled")
        self.command("agent_set", {"id": self.agent_id, "enabled": True, "can_write": True,
                                   "send_mode": "review", "can_publish": False})

    def test_tool_contract(self):
        tools = {t["name"]: t["inputSchema"] for t in self.rpc("tools/list", {})["tools"]}
        self.assertGreater(len(tools), 50)
        self.assertIn("capabilities", tools)
        self.assertEqual(self.call("capabilities")["workspace_id"], self.call("identity")["workspace_id"])
        self.assertIn("workspace_list", tools)
        me = self.call("identity")
        visible = self.call("workspace_list")["items"]
        self.assertEqual([w["id"] for w in visible], [me["workspace_id"]])
        self.assertEqual(self.call("identity", {"workspace_id": visible[0]["id"]}), me)
        self.call("identity", {"workspace_id": uid()}, error=True)
        self.assertTrue({"outreach_status", "grant_list", "newsletter_schedule", "newsletter_report",
                         "newsletter_cancel", "linkedin_invitation_prepare", "linkedin_connection_list"} <= set(tools))
        self.assertFalse({"grant_save", "grant_revoke", "linkedin_credits", "linkedin_invitation_record",
                          "newsletter_authorize"} & set(tools))
        state = self.call("outreach_status")
        for flag in ("prospects_enabled", "autonomy_enabled", "resend_ready", "linkedin_authorized", "linkedin_inmail"):
            self.assertIs(state[flag], False)
        self.assertEqual(state["newsletter_provider"], "resend")
        self.assertNotIn("ses_ready", state)
        self.assertTrue(state["manual_invitations"])
        self.assertEqual(state["newsletter_publish"], "simulation")
        for name in ("grant_save", "grant_revoke", "linkedin_invitation_record", "newsletter_authorize", "linkedin_credits"):
            self.mutate(name, {"id": uid()}, error=True)
            self.command(name, {}, token=self.agent, status=403)
        for path in ("/webhooks/unipile/linkedin", "/webhooks/resend"):
            self.http(path, None, {"type": "message.new"}, status=503)
        self.http("/api/console/state", self.agent, status=403)
        owner_state = self.http("/api/console/state", self.human)["outreach"]
        self.assertIs(owner_state["resend_ready"], False)
        self.assertNotIn("ses_ready", owner_state)
        for collection in ("campaigns", "audiences", "grants", "editions", "invitations"):
            self.assertIsInstance(owner_state[collection], list)
        self.assertNotIn("unsub_token", json.dumps(owner_state))
        self.assertFalse({"agent_set", "approval_decide", "plan_decide", "sender_save",
                          "contact_address_set", "delegation_set", "delivery_resolve"} & set(tools))
        for name, schema in tools.items():
            self.assertFalse(schema["additionalProperties"], name)
            self.assertLessEqual(set(schema.get("required", [])), set(schema["properties"]), name)
        # An owner decision is refused by name as well as absent from the list.
        for name in ("plan_decide", "agent_set", "delegation_set", "delivery_resolve"):
            self.mutate(name, {"id": uid()}, error=True)
        replies = self.call("reply_list")
        self.assertEqual(replies["ingestion"], "not_connected")
        self.assertEqual({r["source"] for r in replies["replies"]} - {"owner simulation"}, set())

    def test_mcp_nested_touch_validation_cursors_and_request_limit(self):
        person, sender, _, campaign, draft = self.outreach()

        # Nested unknown fields like recipient on touches are rejected by MCP schema validation.
        bad_touch = {**draft["touches"][0], "recipient": "spoof@example.invalid"}
        bad_draft = {**draft, "touches": [bad_touch]}
        self.denied("plan_preview", bad_draft, "Unknown argument")
        self.denied("plan_save", {**bad_draft, "request_id": uid()}, "Unknown argument")
        self.assertEqual(self.call("plan_list", {"campaign_id": campaign["id"]})["plans"], [])

        # Invalid channel and non-object touch are also rejected.
        bad_channel = {**draft, "touches": [{**draft["touches"][0], "channel": "fax"}]}
        self.denied("plan_preview", bad_channel, "Unknown channel")
        self.denied("plan_save", {**draft, "request_id": uid(), "touches": ["not-an-object"]},
                    "Each touch must be an object")

        # Invalid string and negative cursors are rejected instead of replaying from 0.
        self.command("inbound_record", {"contact_id": person["id"], "body": "Cursor test reply"})
        for tool in ("events_since", "reply_list"):
            for bad in ("0", "42", "abc", -1, -50, None, True, 1.5):
                self.denied(tool, {"after": bad}, "after must be a non-negative integer")

        # Oversized plan payloads exceeding the 128 KiB (131,072-byte) /mcp body cap receive HTTP 413.
        big_touch = {**draft["touches"][0], "body": "x" * 9000}
        oversized = {**draft, "request_id": uid(), "touches": [big_touch for _ in range(16)]}
        self.rpc("tools/call", {"name": "plan_save", "arguments": oversized}, status=413)

    def test_allow_mode_permission_saves_and_denied_agent_resume_guards(self):
        def restore():
            for who in (self.agent_id, self.second_id):
                self.command("agent_set", {"id": who, "enabled": True, "can_write": True,
                                           "can_publish": False, "send_mode": "review"})
        self.addCleanup(restore)
        self.command("agent_set", {"id": self.agent_id, "enabled": True, "can_write": True,
                                   "can_publish": True, "send_mode": "allow"})
        self.command("agent_set", {"id": self.second_id, "enabled": True, "can_write": True,
                                   "can_publish": True, "send_mode": "allow"})
        self.command("delegation_set", {"admin_id": self.agent_id, "agent_id": self.second_id,
                                        "active": True})
        self.addCleanup(lambda: self.command("delegation_set", {
            "admin_id": self.agent_id, "agent_id": self.second_id, "active": False}))

        _, _, _, campaign, draft = self.outreach()
        plan = self.mutate("plan_save", draft, token=self.second)
        self.assertEqual(self.approve(plan)["approval"], "approved")

        # No-op owner save and delegated save while send_mode=allow keep the approval intact.
        self.command("agent_set", {"id": self.second_id, "enabled": True, "can_write": True,
                                   "can_publish": True, "send_mode": "allow"})
        self.assertEqual(self.call("plan_get", {"id": plan["id"]})["approval"], "approved")
        self.mutate("agent_admin_set", {"id": self.second_id, "can_publish": False})
        self.assertEqual(self.call("plan_get", {"id": plan["id"]})["approval"], "approved")

        # Another agent's approved plan stays approved when second is denied, and second cannot resume it.
        _, _, _, other_campaign, other_draft = self.outreach()
        other_plan = self.mutate("plan_save", other_draft)
        self.assertEqual(self.approve(other_plan)["approval"], "approved")
        paused_other_plan = self.change("plan_save", other_plan, "paused")
        paused_other_campaign = self.change("campaign_save", other_campaign, "paused")

        # Denying second voids its own plan and blocks it from resuming another agent's approved outreach.
        self.mutate("agent_admin_set", {"id": self.second_id, "send_mode": "deny"})
        self.assertEqual(self.call("plan_get", {"id": plan["id"]})["approval"], "invalidated")
        self.assertEqual(self.call("plan_get", {"id": other_plan["id"]})["approval"], "approved")
        self.denied("plan_save", {"request_id": uid(), "id": paused_other_plan["id"],
                                  "version": paused_other_plan["version"], "status": "active"},
                    "Messaging denied", token=self.second)
        self.denied("campaign_save", {"request_id": uid(), "id": paused_other_campaign["id"],
                                      "version": paused_other_campaign["version"], "status": "active"},
                    "Messaging denied", token=self.second)
        # Re-raising send_mode via delegate does not reinstate second's invalidated approval.
        self.mutate("agent_admin_set", {"id": self.second_id, "send_mode": "allow"})
        self.assertEqual(self.call("plan_get", {"id": plan["id"]})["approval"], "invalidated")


def load_tests(loader, _tests, _pattern):
    """Only the tests written here. integration.py runs the inherited ones."""
    return unittest.TestSuite(Lifecycle(n) for n in vars(Lifecycle) if n.startswith("test_"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
