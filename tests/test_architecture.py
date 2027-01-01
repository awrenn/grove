"""Review Grove's shipped roles and connections in rendered deployments."""
import json
from pathlib import Path
import re
import unittest

from test_pool import render


class DeploymentBoundaries(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.direct = render(
            "wakeGateway.enabled=true,issuer.enabled=true,"
            "allowWorkspaceAccess=true,companions.domain=lab.svc.cluster.local,"
            "wakeGateway.clientSelectors[0].app=messenger"
        )
        cls.profiles = [render(), cls.direct, render(
            "storage.mode=pooled,storage.shards.className=block,storage.shards.count=2"
        )]

    def test_no_pod_shells_or_implicit_tunnels(self):
        for docs in self.profiles:
            for (kind, name), obj in docs.items():
                if kind not in ("Role", "ClusterRole"):
                    continue
                for rule in obj["rules"]:
                    if not {"", "*"}.intersection(rule["apiGroups"]):
                        continue
                    with self.subTest(role=name, rule=rule):
                        self.assertFalse({"*", "pods/*", "pods/exec", "pods/attach",
                                          "pods/portforward", "pods/proxy", "services/proxy",
                                          "pods/ephemeralcontainers"}.intersection(rule["resources"]))

    def test_gateway_has_no_fleet_listing_or_storage(self):
        name = "grove-gateway"
        for rule in self.direct["Role", name]["rules"]:
            if {"list", "*"}.intersection(rule["verbs"]):
                self.assertTrue(set(rule["resources"]) <= {"endpointslices", "configmaps"})
                if "configmaps" in rule["resources"]:
                    self.assertEqual(rule.get("resourceNames"), ["grove-account-revisions"])
        pod = self.direct["Deployment", name]["spec"]["template"]["spec"]
        self.assertFalse(any("persistentVolumeClaim" in v for v in pod["volumes"]))

    def test_controller_roles_and_tool_route(self):
        for docs in self.profiles:
            cfg = json.loads(docs["ConfigMap", "grove-runtime"]["data"]["pairs.json"])
            operator = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
            image = operator["containers"][0]["image"]
            self.assertEqual(len({cfg["image"], cfg["toolsImage"], image}), 3)
            self.assertEqual(cfg["toolsEntrypoint"], ["/usr/local/bin/grove-tools"])
            roles = {"agent-operator": [],
                     "grove-gateway": ["gateway"], "grove-storage-0": ["storage-node"],
                     "grove-storage-1": ["storage-node"]}
            for (kind, name), obj in docs.items():
                if kind != "Deployment":
                    continue
                pod = obj["spec"]["template"]["spec"]
                for c in pod["containers"]:
                    with self.subTest(deployment=name, container=c["name"]):
                        if name in roles or c["image"] == image:
                            self.assertEqual(c["image"], image)
                            self.assertNotIn("command", c)
                            self.assertEqual(c.get("args", []), roles[name])
                        self.assertNotIn(c["image"], (cfg["image"], cfg["toolsImage"]))
            self.assertEqual(cfg["directMcpDomain"], "lab.svc.cluster.local")
            self.assertFalse(any(name == "agent-tools" for _, name in docs))
            pod = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
            claims = [v["persistentVolumeClaim"]["claimName"] for v in pod["volumes"]
                      if "persistentVolumeClaim" in v]
            self.assertEqual(claims, ["agent-operator-state"])


class Portability(unittest.TestCase):
    def test_vendor_and_wizard_logic_stays_out_of_the_backend(self):
        coupling = re.compile(r"codex|mattermost|wizard|/home/[^/\s]+/Projects/", re.I)
        for root in ("agent-operator/src", "agent-operator/controller/src", "tools/src", "chart/templates"):
            for path in Path(root).rglob("*"):
                if path.suffix in (".rs", ".json", ".yaml", ".tpl"):
                    with self.subTest(source=path):
                        hit = coupling.search(path.read_text())
                        self.assertIsNone(hit, f"client or site dependency in {path}: {hit}")

    def test_tools_runtime_is_native(self):
        image = Path("tools/Containerfile").read_text().rsplit("\nFROM ", 1)[1]
        self.assertNotRegex(image.lower(), "python|pip install")
        self.assertIn('ENTRYPOINT ["/usr/local/bin/grove-tools"]', image)
