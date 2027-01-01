"""Guard the documented operator surface against additions to the agent tool catalog."""
import json
from pathlib import Path
import re
import unittest


class OperatorInventory(unittest.TestCase):
    def test_agent_tool_names(self):
        catalog = json.loads(Path("tools/src/catalog.json").read_text())
        inventory = Path("docs/operator-api.md").read_text().split("## Human clients")[0]
        documented = set(re.findall(r"`([a-z_]+)`", inventory))
        for key, tool in catalog.items():
            if key.startswith("agents."):
                name = tool["schema"]["name"]
                with self.subTest(tool=key):
                    self.assertEqual(key, f"agents.{name}")
                    self.assertIn(name, documented)
