"""Check a standalone Helm package without accessing the cluster or registry."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import yaml

ROOT = Path(__file__).resolve().parents[1]
HELM = os.environ.get("HELM", "helm")


def main():
    archive = ROOT / "chart/charts/openshell-0.1.14.tgz"
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if digest not in (ROOT / "chart/licenses/README.md").read_text():
        raise ValueError("OpenShell package digest differs from the bundled notice")
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        subprocess.run([HELM, "package", str(ROOT / "chart"), "-d", directory],
                       cwd=work, check=True)
        package, = work.glob("grove-*.tgz")
        values = yaml.safe_load((ROOT / "chart/example.yaml").read_text())
        harness = yaml.safe_load((ROOT / "examples/codex/values.yaml").read_text())
        values["openshell"] = {"enabled": True, "gatewayConfig": {"openshell.supervisor.app_listener": {"base_url": "https://alpha.svc.cluster.local"}}}
        values["node"] = "alpha-worker"
        values["workspace"] = "alpha"
        for key in ("agent", "operator", "tools"):
            config = harness if key == "agent" else values
            config[key]["image"] = "registry.example.org/alpha/" + key + ":test"
        (work / "site.yaml").write_text(yaml.safe_dump(values))
        (work / "codex.yaml").write_text(yaml.safe_dump(harness))
        flags = ["-f", "site.yaml", "-f", "codex.yaml"]
        subprocess.run([HELM, "lint", "--namespace", "alpha", str(package), *flags,
                        "--set", "openshell.agentSandbox.preflight.enabled=false"], cwd=work, check=True)
        data = subprocess.check_output(
            [HELM, "template", "grove", str(package), "--namespace", "alpha",
             "--include-crds", "--api-versions", "agents.x-k8s.io/v1beta1", *flags],
            cwd=work, text=True)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(data) if o}
        for kind, name in [("CustomResourceDefinition", "agents.agents.grove"),
                           ("StatefulSet", "openshell"), ("Deployment", "grove-gitea")]:
            if (kind, name) not in docs:
                raise ValueError(f"Missing {kind} {name}")
        pod = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        if pod["containers"][0]["image"] != values["operator"]["image"]:
            raise ValueError("Unexpected controller image")
        plan = json.loads(docs["ConfigMap", "grove-runtime"]["data"]["pairs.json"])
        expected = {"image": harness["agent"]["image"], "toolsImage": values["tools"]["image"],
                    "entrypoint": harness["agent"]["command"]}
        for key, value in expected.items():
            if plan[key] != value:
                raise ValueError(f"Unexpected {key} in the rendered workload plan")
        if plan["inference"]["baseUrl"] != harness["inference"]["baseUrl"]:
            raise ValueError("The harness inference endpoint did not reach the workload plan")
        print("Standalone package rendered with bundled OpenShell, Gitea and the Codex harness")


if __name__ == "__main__":
    main()
