"""Unipile readiness, capability and owner-command checks over the live Comet HTTP server.

Run by scripts/test.sh against the same disposable loopback server as integration.py.
Uses fictional data only and makes no external network calls.
"""

import json
import unittest

from integration import Comet, uid


class UnipileBindings(Comet):
    def test_unipile_readiness_limitations_and_owner_isolation(self):
        email_sender = self.command("sender_save", {
            "name": "Unipile Mail",
            "channel": "email",
            "address": uid() + "@example.invalid",
            "provider": "unipile",
            "credential_ref": "env:UNIPILE_FICTIONAL_TEST",
            "enabled": False,
        })
        li_sender = self.command("sender_save", {
            "name": "Unipile LinkedIn",
            "channel": "linkedin",
            "address": "fictional-" + uid()[:8],
            "provider": "unipile",
            "credential_ref": "env:UNIPILE_FICTIONAL_TEST",
            "enabled": False,
        })
        bad_alias_sender = self.command("sender_save", {
            "name": "Unipile Bad Alias",
            "channel": "email",
            "address": uid() + "@example.invalid",
            "provider": "unipile",
            "credential_ref": "env:DATABASE_URL",
            "enabled": False,
        })
        # live_providers_disabled remains strictly enforced.
        self.command("sender_save", {
            "id": email_sender["id"],
            "version": email_sender["version"],
            "enabled": True,
        }, status=400)

        # Agents inspect readiness and explicit limitations via sender_list without seeing env var names.
        senders_page = self.call("sender_list", {"limit": 100})
        self.assertEqual(senders_page["live_senders"], 0)
        self.assertFalse(senders_page["external_delivery"])
        self.assertNotIn("UNIPILE_FICTIONAL_TEST", json.dumps(senders_page))
        self.assertNotIn("DATABASE_URL", json.dumps(senders_page))

        by_id = {s["id"]: s for s in senders_page["senders"]}
        mail_info = by_id[email_sender["id"]]
        self.assertEqual(mail_info["availability"], "disabled")
        self.assertEqual(mail_info["connection_status"], "not_connected")
        self.assertFalse(mail_info["account_ready"])
        self.assertFalse(mail_info["ready_for_delivery"])
        # Fails closed when COMET_UNIPILE_WORKSPACE_ALLOWLIST is unconfigured.
        self.assertFalse(mail_info["credentials_configured"])
        self.assertIn("live_providers_disabled", mail_info["blockers"])
        self.assertIn("credential_ref_not_allowlisted", mail_info["blockers"])
        self.assertIn("account_not_connected", mail_info["blockers"])
        self.assertEqual(mail_info["supported_actions"], ["email_send", "email_newsletter_recipient"])
        mail_unsupported = {u["action"] for u in mail_info["unsupported_actions"]}
        self.assertIn("bulk_newsletter_broadcast", mail_unsupported)
        self.assertIn("newsletter_list_and_unsubscribe_management", mail_unsupported)

        bad_alias_info = by_id[bad_alias_sender["id"]]
        self.assertFalse(bad_alias_info["credentials_configured"])
        self.assertIn("credential_ref_not_unipile_alias", bad_alias_info["blockers"])

        li_info = by_id[li_sender["id"]]
        self.assertEqual(li_info["supported_actions"], ["linkedin_message"])
        li_unsupported = {u["action"] for u in li_info["unsupported_actions"]}
        self.assertIn("linkedin_newsletter_publish", li_unsupported)
        self.assertIn("linkedin_inmail", li_unsupported)

        # Owner-only commands work for the workspace owner and fail closed when server allowlist is unset.
        listed = self.command("unipile_account_list", {})
        self.assertFalse(listed["external_delivery"])
        owner_ids = {a["sender_id"] for a in listed["accounts"]}
        self.assertTrue({email_sender["id"], li_sender["id"]} <= owner_ids)

        detail = self.command("unipile_account_get", {"sender_id": email_sender["id"]})
        self.assertIsNone(detail["account"])
        self.assertEqual(detail["credential_ref"], "env:UNIPILE_FICTIONAL_TEST")
        self.assertEqual(detail["readiness"]["connection_status"], "not_connected")
        self.assertFalse(detail["readiness"]["credentials_configured"])

        deliveries = self.command("unipile_delivery_list", {"sender_id": email_sender["id"]})
        self.assertEqual(deliveries["deliveries"], [])

        # Missing server-side allowlist and non-provider alias fail closed without external calls.
        self.command("unipile_connect_start", {"sender_id": email_sender["id"]}, status=400)
        self.command("unipile_connect_start", {"sender_id": bad_alias_sender["id"]}, status=400)
        # Arbitrary owner-supplied provider_account_id without signed callback proof is rejected.
        self.command("unipile_connect_complete", {
            "sender_id": email_sender["id"],
            "provider_account_id": "acc_arbitrary_fictional",
        }, status=400)

        # Agents are rejected on /api/command (403) and on /mcp (Unknown tool).
        self.command("unipile_account_list", {}, token=self.agent, status=403)
        self.command("unipile_connect_start", {"sender_id": email_sender["id"]},
                     token=self.agent, status=403)
        self.call("unipile_account_list", {}, error=True)
        self.call("unipile_connect_start", {"sender_id": email_sender["id"]}, error=True)

        # Other workspace cannot view or query this workspace's Unipile senders.
        other_list = self.command("unipile_account_list", {}, token=self.other_human)
        self.assertNotIn(email_sender["id"], json.dumps(other_list))
        self.command("unipile_account_get", {"sender_id": email_sender["id"]},
                     token=self.other_human, status=400)


def load_tests(loader, _tests, _pattern):
    return unittest.TestSuite(
        UnipileBindings(name)
        for name in loader.getTestCaseNames(UnipileBindings)
        if name.startswith("test_unipile_")
    )


if __name__ == "__main__":
    unittest.main(verbosity=2)
