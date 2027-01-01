import json
import os
import subprocess
import unittest
import yaml


def render(*settings, chart="chart"):
    args = [os.getenv("HELM", "helm"), "template", "grove", chart, "--namespace", "lab"]
    if chart == "chart":
        args += ["-f", "chart/example.yaml", "--include-crds"]
    for setting in settings:
        args.extend(["--set", setting])
    result = subprocess.run(args, text=True, capture_output=True, check=True)
    return {(doc["kind"], doc["metadata"]["name"]): doc
            for doc in yaml.safe_load_all(result.stdout) if doc}


class Storage(unittest.TestCase):
    pooled = "storage.mode=pooled,storage.shards.className=grove-ceph-rbd"

    def test_default_does_not_provision_shards(self):
        docs = render()
        self.assertNotIn(("Deployment", "grove-storage-0"), docs)
        self.assertNotIn("pool", json.loads(docs["ConfigMap", "grove-runtime"]["data"]["pairs.json"]))
        self.assertNotIn(("ServiceAccount", "grove-storage"), docs)

    def test_each_worker_owns_one_claim(self):
        docs = render(self.pooled, "storage.shards.count=2,storage.shards.maxAgents=1")
        config = json.loads(docs["ConfigMap", "grove-runtime"]["data"]["pairs.json"])
        self.assertEqual(config["pool"]["maxAgents"], 1)
        self.assertEqual(config["pool"]["count"], 2)
        self.assertIn(("CustomResourceDefinition", "grovehomes.agents.grove"), docs)
        for i in range(2):
            claim = f"grove-homes-{i}"
            volume = docs["PersistentVolumeClaim", claim]
            self.assertEqual(volume["metadata"]["annotations"]["helm.sh/resource-policy"], "keep")
            self.assertEqual(volume["spec"]["storageClassName"], "grove-ceph-rbd")
            self.assertEqual(volume["spec"]["accessModes"], ["ReadWriteOnce"])
            worker = docs["Deployment", f"grove-storage-{i}"]["spec"]
            self.assertEqual(worker["strategy"]["type"], "Recreate")
            pod = worker["template"]["spec"]
            self.assertEqual(pod["volumes"][0]["persistentVolumeClaim"]["claimName"], claim)
            self.assertEqual(pod["nodeSelector"]["kubernetes.io/hostname"], config["node"])
            self.assertEqual(pod["containers"][0]["env"][0]["value"], str(i))
        self.assertNotIn(("PersistentVolumeClaim", "grove-homes-2"), docs)
        for role in ("agent-operator", "grove-storage"):
            self.assertTrue(any("grovehomes" in r["resources"] for r in docs["Role", role]["rules"]))

    def test_bootstrap_is_scoped_to_runtime(self):
        docs = render(self.pooled, "storage.shards.bootstrap=true")
        config = json.loads(docs["ConfigMap", "grove-runtime"]["data"]["pairs.json"])
        self.assertTrue(config["pool"]["bootstrap"])
        for name in ("policy", "toolsPolicy"):
            self.assertEqual(config[name]["landlock"]["compatibility"], "hard_requirement")
            self.assertFalse(config[name]["filesystem_policy"]["include_workdir"])
        launcher = {"path": "/opt/grove-init"}
        self.assertNotIn(launcher, config["agentBinaries"])
        for name, profile in config["providers"].items():
            self.assertEqual(launcher in profile.get("binaries", []), name == "grove-runtime")
        for opt in ["storage.shards.bootstrap=true",
                    self.pooled + ",storage.shards.bootstrap=true,agent.command[0]=relative"]:
            with self.assertRaises(subprocess.CalledProcessError):
                render(opt)

    def test_invalid_layouts(self):
        for opt in ["storage.mode=pooled", "storage.mode=other", "storage.shards.count=0",
                    "storage.shards.maxAgents=2", "storage.shards.maxAgents=-1",
                    self.pooled + ",operator.bindings.example.claim=pvc"]:
            with self.subTest(opt=opt), self.assertRaises(subprocess.CalledProcessError):
                render(opt)

    def test_ceph_is_separate_and_retained(self):
        docs = render(chart="grove-storage")
        pool = docs["CephBlockPool", "grove-homes"]["spec"]
        self.assertEqual(pool["replicated"]["size"], 3)
        self.assertEqual(pool["failureDomain"], "host")
        sc = docs["StorageClass", "grove-ceph-rbd"]
        self.assertEqual(sc["reclaimPolicy"], "Retain")
        self.assertEqual(sc["parameters"]["csi.storage.k8s.io/fstype"], "ext4")
        self.assertEqual(sc["parameters"]["clusterID"], "lab")
        with self.assertRaises(subprocess.CalledProcessError):
            render("replicas=1", chart="grove-storage")
