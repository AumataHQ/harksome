"""Owner HTTP to external MCP acceptance test in an isolated simulation workspace."""
import datetime as dt
import unittest

from integration import Comet, uid


class Autonomy(Comet):
    def test_owner_modes(self):
        self.addCleanup(self.policy)
        self.assertFalse(self.call("outreach_status")["prospects_enabled"])
        self.assertTrue(self.call("outreach_status")["autonomy_enabled"])

        def choose(level):
            policy = {"id": self.agent_id, "enabled": True, "can_write": True,
                      "send_mode": "review" if level == "review" else "allow",
                      "autonomy_mode": level}
            self.command("agent_set", policy)
            self.assertEqual(self.call("identity")["autonomy_mode"], level)
            self.assertFalse(self.call("outreach_status")["prospects_enabled"])
            self.assertEqual(next(a for a in self.overview()["agents"]
                                  if a["id"] == self.agent_id)["autonomy_mode"], level)

        choose("review")
        person = self.person()
        sender = self.command("sender_save", {"name": "Test", "channel": "email",
                                              "address": uid() + "@example.invalid"})
        audience = self.mutate("audience_save", {"name": "Test", "contact_ids": [person["id"]]})
        first, second = [self.mutate("campaign_save", {"name": name, "audience_id": audience["id"],
                                                       "status": "active"}) for name in ("First", "Second")]
        now = dt.datetime.now(dt.timezone.utc)
        grant = {"agent_id": self.agent_id, "campaign_id": first["id"], "channel": "email",
                 "audience_version": audience["version"], "sender_id": sender["id"],
                 "expires_at": (now + dt.timedelta(days=1)).isoformat(),
                 "max_new_contacts_per_day": 1, "max_touches": 2, "total_budget": 2}
        touch = {"sender_id": sender["id"], "channel": "email", "subject": "Simulation",
                 "body": "Test only", "due_at": (now + dt.timedelta(hours=1)).isoformat()}
        plan = {"campaign_id": second["id"], "contact_id": person["id"], "status": "active",
                "contact_version": person["version"], "touches": [touch]}

        choose("campaign")
        self.command("grant_save", dict(grant, scope="standing"), status=400)
        fixed = self.command("grant_save", grant)
        self.assertEqual(fixed["scope"], "campaign")
        listed = next(g for g in self.call("grant_list")["grants"] if g["id"] == fixed["id"])
        self.assertTrue(listed["sender_enabled"])
        self.assertEqual(listed["campaign_status"], "active")
        self.mutate("plan_save", dict(plan, grant_id=fixed["id"]), error=True)
        self.mutate("plan_save", dict(plan, campaign_id=first["id"], grant_id=fixed["id"]))
        choose("autonomous")
        self.mutate("plan_save", dict(plan, grant_id=fixed["id"]), error=True)
        standing = self.command("grant_save", dict(grant, scope="standing"))
        self.assertTrue(any(g["id"] == standing["id"] and g["scope"] == "standing"
                            for g in self.call("grant_list", {"active_only": True})["grants"]))
        self.mutate("plan_save", dict(plan, grant_id=standing["id"]))
        choose("campaign")
        self.mutate("plan_save", dict(plan, grant_id=standing["id"]), error=True)
        choose("review")
        self.assertFalse(self.call("outreach_status")["prospects_enabled"])


if __name__ == "__main__":
    unittest.main(defaultTest="Autonomy.test_owner_modes")
