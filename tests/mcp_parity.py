"""Compare the running MCP catalog against the console's business operations."""
import re
import unittest
from pathlib import Path

import integration


class SurfaceContract(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        integration.Comet.setUpClass()

    def setUp(self):
        self.client = integration.Comet()
        self.client.setUp()

    def test_console_coverage(self):
        catalog = self.client.rpc("tools/list", {})["tools"]
        names = {tool["name"] for tool in catalog}
        self.assertEqual(len(names), len(catalog))
        for tool in catalog:
            self.assertIsInstance(tool.get("annotations", {}).get("readOnlyHint"), bool, tool["name"])
            if tool["name"] != "workspace_list":
                self.assertIn("workspace_id", tool["inputSchema"]["properties"], tool["name"])
        root = Path(__file__).resolve().parents[1]
        js = "\n".join((root / "web" / path).read_text() for path in ("app.js", "tenants.js"))
        commands = set(re.findall(r"""(?:sendCommand\(\s*|/api/command['"],\s*\{\s*name:\s*)['"]([a-z_]+)""", js))
        commands.update(["contact_create", "contact_update"])
        tenant = set(re.findall(r"""(?:tenantCall|invokeCall)\(\s*['"]([a-z_]+)""", js))
        tenant.update(["agent_link", "sender_save_domain"])
        self.assertGreater(len(commands), 20)
        self.assertGreater(len(tenant), 12)
        # Explicit approval of trust boundaries belongs to the human owner.
        self.assertNotIn("mandate_grant", names)
        for operation in commands:
            self.assertTrue({operation, "owner_" + operation} & names, operation)
        for action in ("agent_create", "accept_transfer", "transfer", "platform"):
            self.assertNotIn("tenant_" + action, names)
        for operation in tenant - {"agent_create", "accept_transfer", "transfer", "platform"}:
            self.assertIn("tenant_" + operation, names)
        for endpoint in set(re.findall(r"\/api\/console\/([a-z-]+)", js)):
            suffix = {"state": "snapshot", "contact": "contact_detail"}.get(endpoint, endpoint.replace("-", "_"))
            self.assertIn("console_" + suffix, names)

if __name__ == "__main__":
    unittest.main()
