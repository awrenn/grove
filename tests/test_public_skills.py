"""Verify the onboarding content independently of the generic gateway."""
from pathlib import Path
import unittest

import yaml


class PublicSkills(unittest.TestCase):
    def test_public_catalog(self):
        root = Path("agent-operator/controller/src/human/gateway/skills")
        names = (root / "catalog.txt").read_text().splitlines()
        self.assertEqual(len(names), len(set(names)))
        self.assertLessEqual({
            "grove-add-ssh-key", "grove-codex-desktop", "grove-codex-tui",
            "grove-download", "grove-one-shot", "grove-schedule-github-issues",
        }, set(names))
        for name in names:
            with self.subTest(name=name):
                self.assertRegex(name, r"^[a-z0-9]+(-[a-z0-9]+)*$")
                page = root / name / "SKILL.md"
                self.assertFalse(page.is_symlink() or page.parent.is_symlink())
                header, body = page.read_text().split("\n---\n", 1)
                metadata = yaml.safe_load(header)
                self.assertEqual(metadata["name"], name)
                self.assertTrue(metadata["description"].strip())
                self.assertTrue(body.strip())
