"""Business record checks. Run with the same two disposable workspaces as integration.py."""

import unittest

from integration import Comet, uid


class Records(Comet):
    def test_records_graph_and_version(self):
        first, second = self.person(), self.person()
        company = self.mutate("record_save", {"kind": "company", "title": uid()})
        contacts = [first["id"], second["id"]]
        fields = {"amount_minor": 65000, "currency": "EUR", "labels": ["pilot"]}
        payload = {"kind": "deal", "title": uid(), "notes": "Bluebird",
                   "stage": "Waiting on finance", "parent_id": company["id"],
                   "contact_ids": contacts, "properties": fields}
        key = uid()
        deal = self.mutate("record_save", payload, key=key)
        self.assertEqual(self.mutate("record_save", payload, key=key), deal)
        ref = {"id": deal["id"]}
        context = self.call("record_get", ref)
        self.assertEqual(context["record"]["properties"], fields)
        self.assertEqual(context["parent"]["title"], company["title"])
        self.assertCountEqual([p["id"] for p in context["contacts"]], contacts)
        hits = self.call("record_search", {"stage": payload["stage"], "kind": "deal",
                                           "contact_id": second["id"], "query": "BLUEBIRD"})
        self.assertEqual([r["id"] for r in hits["records"]], [deal["id"]])
        self.mutate("record_save", {"id": company["id"], "version": company["version"],
                                    "parent_id": deal["id"]}, error=True)
        patch = {**ref, "version": deal["version"], "stage": "New direction"}
        edited = self.mutate("record_save", patch)
        self.assertEqual(edited["version"], deal["version"] + 1)
        self.assertEqual(edited["properties"], fields)
        self.assertCountEqual(edited["contact_ids"], contacts)
        self.mutate("record_save", patch, error=True)
        self.mutate("record_save", {**ref, "stage": "No version"}, error=True)
        unlinked = self.mutate("record_save", {**ref, "version": edited["version"],
                                                "contact_ids": [], "parent_id": None})
        self.assertEqual(unlinked["contact_ids"], [])
        self.assertIsNone(unlinked["parent_id"])

    def test_records_permissions_and_foreign_keys(self):
        local = self.person()
        other = self.mutate("contact_create", {"name": "Other", "email": uid() + "@example.invalid"},
                            token=self.other_agent)
        payload = {"kind": "ticket", "title": uid(), "contact_ids": [local["id"]]}
        ticket = self.mutate("record_save", payload)
        ref = {"id": ticket["id"]}
        patch = {**ref, "version": ticket["version"], "notes": "Must roll back"}
        self.call("record_get", ref, token=self.other_agent, error=True)
        self.mutate("record_save", patch, token=self.other_agent, error=True)
        self.mutate("record_save", {**patch, "contact_ids": [other["id"]]}, error=True)
        self.mutate("record_save", {"kind": "task", "title": uid(), "parent_id": ticket["id"]},
                    token=self.other_agent, error=True)
        self.assertEqual(self.call("record_get", ref)["record"], ticket)
        self.assertNotIn(ticket["id"], [r["id"] for r in self.overview(self.other_human)["records"]])
        self.assertEqual(self.call("record_search", {"query": ticket["title"]},
                                   token=self.other_agent)["records"], [])
        self.addCleanup(self.policy)
        self.policy(write=False)
        self.mutate("record_save", patch, error=True)

    def test_records_pagination_and_context(self):
        contact = self.person()
        for kind in ("task", "meeting", "ticket"):
            self.mutate("record_save", {"kind": kind, "title": uid(), "contact_ids": [contact["id"]]})
        query = {"contact_id": contact["id"], "limit": 2}
        page = self.call("record_search", query)
        tail = self.call("record_search", {**query, "after_id": page["after_id"]})
        self.assertEqual(len(page["records"]), 2)
        self.assertCountEqual([r["kind"] for r in page["records"] + tail["records"]],
                              ["task", "meeting", "ticket"])
        timeline = self.call("contact_context", {"id": contact["id"]})["events"]
        self.assertEqual(sum(e["kind"] == "record.created" for e in timeline), 3)
        self.mutate("record_save", {"kind": "unknown", "title": uid()}, error=True)
        self.mutate("record_save", {"kind": "task", "title": uid(), "properties": []}, error=True)


def load_tests(loader, tests, pattern):
    return unittest.TestSuite(Records(name) for name in loader.getTestCaseNames(Records)
                              if name.startswith("test_records_"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
