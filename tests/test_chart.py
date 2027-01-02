import json
from pathlib import Path
import subprocess
import tempfile
import unittest
import os
import base64
import yaml


def render(*args):
    return subprocess.run(
        [
            os.environ.get("HELM", "helm"),
            "template",
            "grove",
            "chart",
            "--namespace",
            "other",
            "--include-crds",
            *args,
        ],
        capture_output=True,
        text=True,
    )


class Chart(unittest.TestCase):

    def test_sandbox_resource_policy(self):
        def configured(values):
            return render("-f", "chart/example.yaml", "--set", values)

        for bad in ("defaults.agent.cpuMillis=0", "maximum.memoryMiB=128",
                    "defaults.gpu=true", "sharedGpu=mistyped"):
            self.assertNotEqual(configured("sandboxResources." + bad).returncode, 0)
        result = configured("sandboxResources.sharedGpu=true,sandboxResources.defaults.tools.cpuMillis=500")
        self.assertEqual(result.returncode, 0, result.stderr)
        operator = next(d for d in yaml.safe_load_all(result.stdout)
                        if d and d["kind"] == "Deployment" and d["metadata"]["name"] == "agent-operator")
        env = operator["spec"]["template"]["spec"]["containers"][0]["env"]
        policy = json.loads(next(v["value"] for v in env if v["name"] == "GROVE_SANDBOX_RESOURCES"))
        self.assertTrue(policy["sharedGpu"])
        self.assertEqual(policy["defaults"]["tools"]["cpuMillis"], 500)
        self.assertEqual(policy["defaults"]["agent"]["memoryMiB"], 4096)

    def test_audit_configuration(self):
        def configured(audit, *extra):
            return render("-f", "chart/example.yaml", "--set",
                          "companions.domain=other.svc.cluster.local",
                          "--set-json", "tools.audit=" + json.dumps(audit), *extra)

        def check(output, expected):
            self.assertEqual(output.returncode, 0, output.stderr)
            runtime = next(o for o in yaml.safe_load_all(output.stdout)
                           if o and o["kind"] == "ConfigMap" and o["metadata"]["name"] == "grove-runtime")
            self.assertEqual(json.loads(runtime["data"]["pairs.json"])["audit"], expected)

        for enabled in (True, False):
            audit = {"enabled": enabled, "sink": None}
            check(configured(audit), {"enabled": enabled})
        audit = {"enabled": True, "sink": {"type": "s3", "provider": "writer",
                 "endpoint": "https://s3.example.org", "bucket": "grove-audit"}}
        self.assertIn("Unknown audit provider", configured(audit).stderr)
        provider = ("--set", "tools.providers.writer.id=writer")
        check(configured(audit, *provider), audit)
        audit["sink"]["endpoint"] = "http://s3.example.org"
        self.assertIn("HTTPS audit endpoint", configured(audit, *provider).stderr)

    def test_site_configuration_rolls_operator(self):
        def rendered(workspace, marker):
            settings = {"workspace": workspace, "directMcpDomain": "other.svc.cluster.local"}
            files = {"pairs.json":json.dumps(settings), "settings.txt":marker}
            return render("-f","chart/example.yaml","--set",
                          "companions.domain=other.svc.cluster.local,agent.image=,tools.image=",
                          "--set-json","tools.configuration="+json.dumps(files))
        workspace = yaml.safe_load(Path("chart/example.yaml").read_text())["workspace"]
        self.assertNotEqual(rendered("wrong", "first").returncode, 0)
        revisions = []
        for marker in ("first","second"):
            output = rendered(workspace,marker)
            self.assertEqual(output.returncode,0,output.stderr)
            docs = {(o["kind"],o["metadata"]["name"]):o for o in yaml.safe_load_all(output.stdout) if o}
            self.assertEqual(docs["ConfigMap","grove-runtime"]["data"]["settings.txt"], marker)
            revisions.append(docs["Deployment","agent-operator"]["spec"]["template"]["metadata"]["annotations"])
        self.assertNotEqual(*revisions)

    def test_additional_mcp_server_is_capability_bound(self):
        server = dict(name="notes", capability="notes.read", image="notes:v1", command=["/app/notes"])
        args = ["-f","chart/example.yaml","--set-json","tools.additionalServer="+json.dumps(server)]
        result = render(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        data = next(d["data"] for d in yaml.safe_load_all(result.stdout)
                    if d and d["kind"]=="ConfigMap" and d["metadata"]["name"]=="grove-runtime")
        cfg=json.loads(data["pairs.json"])
        self.assertEqual(cfg["additionalServer"], server)
        self.assertEqual(cfg["toolBindings"]["notes.read"], "notes")
        self.assertNotEqual(render(*args,"--set","tools.additionalServer.name=agents").returncode,0)

    def test_direct_mcp_requires_matching_dns(self):
        args = ("-f", "chart/example.yaml", "--set", "companions.domain=bad.test")
        self.assertNotEqual(render(*args).returncode, 0)
        out = render(*args, "--set", "companions.domain=other.svc.cluster.local")
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(out.stdout) if o}
        config = json.loads(docs["ConfigMap","grove-runtime"]["data"]["pairs.json"])
        self.assertEqual(config["directMcpDomain"], "other.svc.cluster.local")
        rules = docs["Role","agent-operator"]["rules"]
        self.assertIn({"apiGroups":[""],"resources":["pods","services"],"verbs":["get","create","delete"]},rules)
        volumes = docs["Deployment","agent-operator"]["spec"]["template"]["spec"]["volumes"]
        self.assertIn({"name":"application","configMap":{"name":"grove-application-ca"}},volumes)

    def test_direct_mcp_bundled_supervisor_trust(self):
        args = ("-f", "chart/example.yaml", "-f", "chart/example-direct-mcp.yaml",
                "--namespace", "grove", "--api-versions", "agents.x-k8s.io/v1beta1")
        out = render(*args)
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(out.stdout) if o}
        pod = docs["StatefulSet","openshell"]["spec"]["template"]["spec"]
        binding = docs["RoleBinding","grove-supervisor-trust"]
        self.assertEqual(binding["subjects"][0]["name"], pod["serviceAccountName"])
        self.assertEqual(docs["Role","grove-supervisor-trust"]["rules"],
                         [{"apiGroups":[""],"resources":["configmaps"],"verbs":["get","create"]}])
        volume, = [v for v in pod["volumes"] if v["name"] == "grove-app-ca"]
        path = volume["configMap"]["items"][0]["path"]
        self.assertIn("/", path)
        mount, = [m for m in pod["containers"][0]["volumeMounts"] if m["name"] == volume["name"]]
        config = docs["ConfigMap","openshell-config"]["data"]["gateway.toml"]
        self.assertIn(f'additional_ca_bundle = "{mount["mountPath"]}/{path}"', config)
        self.assertIn("enable_gateway_service_routing = false", config)

    def test_agent_lookup_timeout(self):
        args = ("-f", "chart/example.yaml")
        for invalid in ("0", "-1", "1.5"):
            self.assertNotEqual(render(*args, "--set", f"operator.agentLookupTimeoutSeconds={invalid}").returncode, 0)
        for extra, expected in [((), "60"), (("--set", "operator.agentLookupTimeoutSeconds=15"), "15")]:
            out = render(*args, *extra)
            self.assertEqual(out.returncode, 0, out.stderr)
            operator = next(o for o in yaml.safe_load_all(out.stdout)
                            if o and o["kind"] == "Deployment" and o["metadata"]["name"] == "agent-operator")
            env = operator["spec"]["template"]["spec"]["containers"][0]["env"]
            self.assertIn({"name":"GROVE_AGENT_LOOKUP_TIMEOUT_SECONDS","value":expected}, env)

    def test_default_reconciliation_width(self):
        for extra in [(), ("--set", "operator.reconcileConcurrency=null")]:
            out = render("-f", "chart/example.yaml", *extra)
            self.assertEqual(out.returncode, 0, out.stderr)
            operator = next(o for o in yaml.safe_load_all(out.stdout)
                            if o and o["kind"] == "Deployment" and o["metadata"]["name"] == "agent-operator")
            env = {v["name"]: v.get("value") for v in operator["spec"]["template"]["spec"]["containers"][0]["env"]}
            self.assertEqual(env["GROVE_RECONCILE_CONCURRENCY"], "8")
            self.assertEqual(env["GROVE_SANDBOX_CONCURRENCY"], "4")

    def test_sandbox_concurrency(self):
        args = ("-f", "chart/example.yaml", "--set")
        for n in [0, 65]:
            self.assertNotEqual(render(*args, f"operator.sandboxConcurrency={n}").returncode, 0)
            self.assertNotEqual(render(*args, f"operator.reconcileConcurrency={n}").returncode, 0)
        out = render(*args, "operator.sandboxConcurrency=7,operator.reconcileConcurrency=3")
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(out.stdout) if o}
        env = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]["containers"][0]["env"]
        self.assertIn({"name":"GROVE_SANDBOX_CONCURRENCY","value":"7"},env)
        self.assertEqual([v["value"] for v in env if v["name"] == "GROVE_RECONCILE_CONCURRENCY"],
                         ["3"])

    def test_private_history_has_no_shared_claim(self):
        result = render("-f", "chart/example.yaml")
        self.assertEqual(result.returncode, 0, result.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(result.stdout) if o}
        self.assertNotIn(("PersistentVolumeClaim", "memory-archive"), docs)
        pod = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        for volume in pod["volumes"]:
            self.assertNotEqual(volume.get("persistentVolumeClaim",{}).get("claimName"), "memory-archive")
        self.assertNotIn('"/history"',json.dumps(pod))

    def test_external_gateway_and_git_coordinates(self):
        result = render("-f", "chart/example.yaml", "--set",
            "clusterDomain=corp.test,gatewayService=edge,gatewayPodPort=7443,"
            "gatewayClientSecret=edge-tls,gatewayConfigMap=edge-config,"
            "gitea.enabled=false,gitea.host=git.example,gitea.port=443,gitea.scheme=https,gitea.useExistingSecret=true")
        self.assertEqual(result.returncode, 0, result.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(result.stdout) if o}
        settings = json.loads(docs["ConfigMap", "grove-runtime"]["data"]["pairs.json"])
        self.assertEqual(settings["repositoryUrl"], "https://git.example:443")
        self.assertEqual(settings["bindings"], {})
        self.assertEqual(settings["historyConfigMaps"], {})
        spec = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        env = {v["name"]:v.get("value") for v in spec["containers"][0]["env"]}
        self.assertEqual(env["GATEWAY"], "https://edge.other.svc.corp.test:7443")
        self.assertIn("edge-tls", str(spec["volumes"]))
        self.assertEqual(env["GROVE_GATEWAY_SERVICE"], "edge")
        self.assertEqual(env["GROVE_GATEWAY_POD_PORT"], "7443")
        volumes = {v["name"]: v for v in spec["volumes"]}
        self.assertEqual(volumes["gateway-config"]["configMap"]["name"], "edge-config")
        self.assertEqual({v["key"] for v in volumes["framework"]["configMap"]["items"]},
                         {"pairs.json", "grove-runtime.yaml", "agent-operator.yaml"})
        self.assertNotEqual(render("-f", "chart/example.yaml", "--set", "gitea.scheme=ftp").returncode, 0)

    def test_bundled_gateway_with_custom_dns(self):
        args = ["-f", "chart/example.yaml", "--api-versions", "agents.x-k8s.io/v1beta1",
                "--set", "clusterDomain=corp.test,openshell.enabled=true,openshell.fullnameOverride=edge",
                "--set",r"openshell.gatewayConfig.openshell\.supervisor\.app_listener.base_url=https://other.svc.corp.test"]
        self.assertIn("grpcEndpoint", render(*args).stderr)
        result = render(*args, "--set", "openshell.server.grpcEndpoint=https://edge.other.svc:8080")
        self.assertEqual(result.returncode, 0, result.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o for o in yaml.safe_load_all(result.stdout) if o}
        config = docs["ConfigMap", "edge-config"]["data"]["gateway.toml"]
        self.assertIn('grpc_endpoint = "https://edge.other.svc:8080"', config)
        self.assertIn("--server-san=edge.other.svc\n", result.stdout)
        pod = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        # OpenShell's musl resolver needs the search path to expand SERVICE.NS.svc.
        options = pod.get("dnsConfig", {}).get("options", [])
        self.assertFalse(any(o["name"] == "ndots" and int(o["value"]) <= 2 for o in options))
        for container in pod["containers"] + pod.get("initContainers", []):
            for entry in container.get("env", []):
                if entry["name"] == "GATEWAY":
                    self.assertEqual(entry["value"], "https://edge.other.svc:8080")

    def test_inference_settings(self):
        args = ["-f", "chart/example.yaml", "-f", "examples/codex/values.yaml"]
        for extra in ({}, {"allowUninspectedCredentials": True}, {"provider":"model-service", "apiKeyEnv":"MODEL_KEY"}):
            result = render(*args, *[f"--set=inference.{k}={v}" for k,v in extra.items()])
            self.assertEqual(result.returncode, 0, result.stderr)
            deployment = next(o for o in yaml.safe_load_all(result.stdout)
                              if o and o["kind"] == "Deployment" and o["metadata"]["name"] == "agent-operator")
            env = deployment["spec"]["template"]["spec"]["containers"][0]["env"]
            value = next(e["value"] for e in env if e["name"] == "GROVE_INFERENCE")
            self.assertEqual(json.loads(value), dict(model="example-model",
                baseUrl="http://inference.models.svc.cluster.local:8000/v1", **extra))
        self.assertNotEqual(render("-f", "chart/example.yaml",
            "--set=inference.allowUninspectedCredentials=true").returncode, 0)
        for setting in ("allowUninspectedCredentials=yes", "provider=unpaired", "apiKeyEnv=UNPAIRED", "apiKey=raw",
                        "baseUrl=https://user:secret@host", "baseUrl=https://host?key=secret"):
            result = render(*args, "--set", "inference." + setting)
            self.assertNotEqual(result.returncode, 0, setting)

    def test_missing_config(self):
        self.assertNotEqual(render().returncode, 0)

    def test_bundled_gateway_does_not_require_grove_discovery(self):
        result = render("-f", "chart/example.yaml", "--set",
                        r"openshell.gatewayConfig.openshell\.supervisor\.app_listener.base_url=https://other.svc.cluster.local", "--set", "openshell.enabled=true,allowWorkspaceAccess=true,issuer.enabled=true",
                        "--api-versions", "agents.x-k8s.io/v1beta1")
        self.assertEqual(result.returncode, 0, result.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o
                for o in yaml.safe_load_all(result.stdout) if o}
        pod = docs["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        env = {v["name"]: v for v in pod["containers"][0]["env"]}
        self.assertEqual(env["GROVE_WORKSPACE_ACCESS"]["value"], "enabled")
        config = docs["ConfigMap", "openshell-config"]["data"]["gateway.toml"]
        self.assertNotIn("[openshell.gateway.oidc]", config)
        self.assertNotIn("grove-issuer", str(docs["StatefulSet", "openshell"]))
        self.assertIn("GROVE_ISSUER", env)
        ingress = docs["NetworkPolicy", "agent-operator"]["spec"]["ingress"]
        self.assertNotIn(9443, [port["port"] for rule in ingress for port in rule["ports"]])

    def test_isolation_is_a_release_setting(self):
        base = ("-f", "chart/example.yaml")
        missing = render(*base, "--set", "isolation.defaultSecure=true")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("isolation.secureRuntimeClass", missing.stderr)
        for extra, expected in [
            ([], ("false", "")),
            (["--set", "isolation.secureRuntimeClass=alternative"], ("false", "alternative")),
            (["--set", "isolation.secureRuntimeClass=vm,isolation.defaultSecure=true"], ("true", "vm")),
        ]:
            out = render(*base, *extra)
            self.assertEqual(out.returncode, 0, out.stderr)
            deployment = next(x for x in yaml.safe_load_all(out.stdout)
                              if x and x["kind"] == "Deployment" and x["metadata"]["name"] == "agent-operator")
            pod = deployment["spec"]["template"]["spec"]
            self.assertNotIn("runtimeClassName", pod)
            env = {e["name"]: e.get("value") for e in pod["containers"][0]["env"]}
            self.assertEqual((env["GROVE_DEFAULT_SECURE"], env["GROVE_SECURE_RUNTIME_CLASS"]), expected)

    def test_bundled_listener_and_access(self):
        values = {
            "companions": {"domain": "other.svc.cluster.local"},
            "openshell": {"enabled": True, "gatewayConfig": {
                "openshell.supervisor.app_listener": {
                    "enabled": True, "port": 9443, "base_url": "https://other.svc.cluster.local"},
                "openshell.drivers.kubernetes.sandbox_runtime.app_listener": {
                    "tls_secret_name": "grove-application-tls"}
            }}
        }
        with tempfile.NamedTemporaryFile(mode="w") as settings:
            yaml.safe_dump(values, settings)
            settings.flush()
            out = render("-f", "chart/example.yaml", "-f", settings.name,
                         "--api-versions", "agents.x-k8s.io/v1beta1")
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {(x["kind"], x["metadata"]["name"]): x for x in yaml.safe_load_all(out.stdout) if x}
        config = docs["ConfigMap", "openshell-config"]["data"]["gateway.toml"]
        self.assertIn("[openshell.supervisor.app_listener]", config)
        self.assertIn("https://other.svc.cluster.local", config)
        self.assertIn('tls_secret_name = "grove-application-tls"', config)
        rules = docs["Role", "agent-operator"]["rules"]
        policy = next(rule for rule in rules if "networkpolicies" in rule["resources"])
        self.assertEqual(set(policy["verbs"]), {"get", "create", "delete", "patch"})

    def test_companion_egress(self):
        base = ["-f", "chart/example.yaml"]
        def policies(*args):
            out = render(*base, *args)
            self.assertEqual(out.returncode, 0, out.stderr)
            return {x["metadata"]["name"]: x["spec"] for x in yaml.safe_load_all(out.stdout)
                    if x and x["kind"] == "NetworkPolicy"}
        rules = policies()
        self.assertNotIn("grove-companion-api", rules)
        deny = rules["grove-companion-egress"]
        self.assertEqual(deny["egress"], [])
        self.assertEqual(deny["policyTypes"], ["Egress"])
        self.assertEqual(deny["podSelector"]["matchExpressions"],
                         [{"key": "workloads.grove/companion", "operator": "Exists"}])
        def endpoints(ip):
            return ["--set-json", "companions.kubernetesApiEndpoints=" +
                    json.dumps([dict(ip=ip, port=6443)])]
        for addr, mask in [("192.0.2.1", "32"), ("2001:db8::1", "128")]:
            api = policies(*endpoints(addr))["grove-companion-api"]
            self.assertEqual(api["podSelector"]["matchLabels"], {"workloads.grove/kubernetes-api": "true"})
            self.assertEqual(api["egress"], [{"to": [{"ipBlock": {"cidr": addr + "/" + mask}}],
                                              "ports": [{"port": 6443, "protocol": "TCP"}]}])
        self.assertNotEqual(render(*base, *endpoints("0.0.0.0/0")).returncode, 0)

    def test_companion_trust(self):
        base = ["-f", "chart/example.yaml", "--set", "openshell.enabled=false,companions.domain=other.svc.cluster.local"]
        out = render(*base)
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {x["metadata"]["name"]: x for x in yaml.safe_load_all(out.stdout) if x}
        ca = docs["grove-application-ca"]["data"]
        self.assertEqual(list(ca), ["ca.crt"])
        secret = docs["grove-application-tls"]["data"]
        self.assertEqual(base64.b64decode(secret["ca.crt"]).decode(), ca["ca.crt"])
        self.assertNotIn(base64.b64decode(secret["tls.key"]).decode(), ca.values())
        external = render(*base, "--set", "companions.useExistingTLS=true")
        self.assertEqual(external.returncode, 0, external.stderr)
        self.assertNotIn("name: grove-application-tls", external.stdout)

    def test_pair(self):
        out = render("-f", "chart/example.yaml", "--set", "clusterDomain=kube.test,gitea.node=git-node,gitea.storageClassName=archive-class")
        self.assertEqual(out.returncode, 0, out.stderr)
        manifests = {
            (x["kind"], x["metadata"]["name"]): x
            for x in yaml.safe_load_all(out.stdout)
            if x
        }
        self.assertEqual(
            {name for kind, name in manifests if kind == "CustomResourceDefinition"},
            {plural + ".agents.grove" for plural in (
                "agents", "agentprofiles", "agentruns", "agentrevisions", "agenttrusts", "agentschedules", "groverolebindings", "grovegroups", "wakedemands", "grovehomes", "grovebackups", "groveagentbackups"
            )},
        )
        rules = manifests["Role", "agent-operator"]["rules"]
        self.assertEqual([r["verbs"] for r in rules if "agenttrusts" in r["resources"]],
                         [["get", "list", "watch", "create", "update"]])
        for resource in ("groverolebindings", "grovegroups"):
            self.assertEqual([r["verbs"] for r in rules if resource in r["resources"]], [["get", "list", "watch"]])
        data = manifests["ConfigMap", "grove-runtime"]["data"]
        settings = json.loads(data["pairs.json"])
        self.assertEqual(
            settings["operatorURL"],
            "http://agent-operator.other.svc.kube.test:8080/v1/call",
        )
        self.assertEqual(manifests["PersistentVolumeClaim","grove-gitea"]["spec"]["storageClassName"],"archive-class")
        for kind, name in [("Deployment","grove-gitea"),("Job","grove-gitea-bootstrap")]:
            self.assertEqual(manifests[kind,name]["spec"]["template"]["spec"]["nodeSelector"]["kubernetes.io/hostname"],"git-node")
        self.assertNotEqual(settings["image"], settings["toolsImage"])
        self.assertEqual(settings["node"], "worker-1")
        pod = manifests["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        self.assertEqual(pod["nodeSelector"]["kubernetes.io/hostname"], "worker-1")
        self.assertFalse(any(name.endswith(".py") for name in data))
        controller = Path("agent-operator/controller").resolve()
        subprocess.run(["cargo", "build", "--locked", "--bin", "agent-controller"], cwd=controller, check=True)
        binary = Path(os.environ.get("CARGO_TARGET_DIR", controller / "target")).resolve() / "debug/agent-controller"
        from uuid import uuid4
        row = dict(id=str(uuid4()),workspace="grove",name="t-o1234567890abcdef",labels={
            "runtime.grove/task":"o1234567890abcdef","agents.grove/agent":str(uuid4()),"runtime.grove/run":str(uuid4()),
            "runtime.grove/tools":"operator","runtime.grove/profile":"operator","agents.grove/tools":"agents"})
        def plan(owner):
            return subprocess.run([binary,"tool-plan"],input=json.dumps(dict(row=owner, settings=settings)),
                                  capture_output=True,text=True)
        run = row["labels"]["runtime.grove/run"]
        self.assertNotEqual(plan(row).returncode, 0)
        row["labels"]["runtime.grove/direct-mcp"] = run
        result = plan(row)
        self.assertEqual(result.returncode, 0, result.stderr)
        launch = json.loads(result.stdout)
        self.assertEqual(launch["claim"],"task-o1234567890abcdef-home")
        import hashlib
        uid=row["labels"]["agents.grove/agent"]
        repo="/memory-archivist/memory-"+hashlib.sha256(uid.encode()).hexdigest()+".git"
        self.assertTrue(launch["env"]["MEMORY_REMOTE"].endswith(repo))
        self.assertNotIn("ARCHIVE_AUTH",launch["env"])
        profile=launch["memoryProfile"]
        self.assertEqual(launch["grants"][profile["id"]],["ARCHIVE_AUTH"])
        self.assertEqual([r["allow"]["path"] for r in profile["endpoints"][0]["rules"]],[repo+"/info/refs",repo+"/git-receive-pack"])
        self.assertEqual(len(launch["grants"]),2)
        self.assertFalse(any(k.startswith("runtime-") for k in launch["grants"]))
        for change in (dict(workspace="other"),dict(name="t-wrong")):
            self.assertNotEqual(plan(dict(row, **change)).returncode, 0)
        peer = "md-" + hashlib.sha256(run.encode()).hexdigest()[:16]
        self.assertEqual(launch["name"], peer)
        self.assertEqual(launch["env"]["MCP_AUTHORITY"], f"grove--{peer}.other.svc.kube.test:9443")
        row["labels"]["runtime.grove/direct-mcp"] = str(uuid4())
        self.assertNotEqual(plan(row).returncode, 0)

    def test_reader_is_separate_from_writer(self):
        args = ["-f", "chart/example.yaml","--set","gitea.reader.enabled=true"]
        out=render(*args)
        self.assertEqual(out.returncode,0,out.stderr)
        docs={(o["kind"],o["metadata"]["name"]):o for o in yaml.safe_load_all(out.stdout) if o}
        self.assertIn(("Secret","grove-memory-reader"),docs)
        op=docs["Deployment","agent-operator"]["spec"]["template"]["spec"]
        self.assertIn("grove-memory-reader",str(op["volumes"]))
        self.assertIn("memory-archive-writer",str(op["volumes"]))
        for setting in ["gitea.reader.username=memory-archivist","gitea.reader.secret=memory-archive-writer"]:
            self.assertNotEqual(render(*args,"--set",setting).returncode,0)

    def test_credentials(self):
        def objects(*args):
            out = render("-f", "chart/example.yaml", *args)
            self.assertEqual(out.returncode, 0, out.stderr)
            return {
                (r["kind"], r["metadata"]["name"]): r
                for r in yaml.safe_load_all(out.stdout)
                if r
            }
        generated = objects()
        passwords = set()
        for name in ["grove-gitea-admin", "memory-archive-writer", "grove-bootstrap"]:
            data = generated["Secret", name]["data"]
            encoded = data["token" if name == "grove-bootstrap" else "password"]
            self.assertEqual(len(base64.b64decode(encoded)), 48)
            passwords.add(encoded)
        self.assertEqual(len(passwords), 3)
        self.assertIn(("Secret", "grove-issuer"), generated)
        existing = objects(
            "--set",
            "gitea.useExistingSecret=true,gitea.admin.useExistingSecret=true,issuer.useExisting=true,bootstrap.useExistingSecret=true,gitea.secret=op-writer,gitea.admin.secret=op-admin,bootstrap.secret=op-bootstrap",
        )
        self.assertEqual({n for k, n in existing if k == "Secret"}, {"grove-application-tls"})
        job = existing["Job", "grove-gitea-bootstrap"]
        self.assertEqual(
            job["metadata"]["annotations"]["helm.sh/hook"], "post-install,post-upgrade"
        )
        self.assertIn("op-admin", str(job))
        self.assertNotIn("op-admin", str(existing["Deployment", "agent-operator"]))
        self.assertIn("op-writer", str(existing["Deployment", "agent-operator"]))
        self.assertIn("op-bootstrap", str(existing["Deployment", "agent-operator"]))
        external = objects(
            "--set",
            "gitea.enabled=false,gitea.host=git.internal,gitea.useExistingSecret=true",
        )
        self.assertNotIn(("Job", "grove-gitea-bootstrap"), external)
        self.assertNotIn(("Deployment", "grove-gitea"), external)
        self.assertNotIn(("Secret", "memory-archive-writer"), external)
        for value in (
            "gitea.admin.username=memory-archivist",
            "gitea.admin.secret=memory-archive-writer",
            "gitea.enabled=false",
        ):
            self.assertNotEqual(
                render("-f", "chart/example.yaml", "--set", value).returncode, 0
            )

    def test_upgrade(self):
        # Supply prior API responses offline, since helm template has no cluster.
        import shutil
        with tempfile.TemporaryDirectory() as tmp:
            chart = Path(tmp) / "chart"
            shutil.copytree("chart", chart)
            path = chart / "templates/credentials.yaml"
            template = path.read_text()
            previous = base64.b64encode(b"preserved-password").decode()
            path.write_text(template.replace(
                'lookup "v1" "Secret" $.Release.Namespace $account.secret',
                'dict "data" (dict "username" ($account.username | b64enc) "password" "' + previous + '")'
            ))
            def upgrade():
                return subprocess.run([os.environ.get("HELM", "helm"), "template",
                    "grove", str(chart), "--is-upgrade", "-f", "chart/example.yaml"],
                    capture_output=True, text=True)
            result = upgrade()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.count(previous), 2)
            path.write_text(template.replace(
                'lookup "v1" "PersistentVolumeClaim" $.Release.Namespace "grove-gitea"',
                'dict "kind" "PersistentVolumeClaim"'))
            self.assertIn("Restore missing Secret", upgrade().stderr)

    def test_bootstrap_preserves_token_and_rejects_invalid_state(self):
        import shutil
        with tempfile.TemporaryDirectory() as tmp:
            chart = Path(tmp) / "chart"
            shutil.copytree("chart", chart)
            path = chart / "templates/identity.yaml"
            original = path.read_text()
            for token in (b"x" * 48, b"short", b""):
                encoded = base64.b64encode(token).decode()
                path.write_text(original.replace(
                    'lookup "v1" "Secret" .Release.Namespace .Values.bootstrap.secret',
                    'dict "data" (dict "token" "' + encoded + '")'
                ))
                result = subprocess.run(
                    [os.environ.get("HELM", "helm"), "template", "grove", str(chart),
                     "-f", "chart/example.yaml"], capture_output=True, text=True
                )
                if len(token) >= 32:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn(encoded, result.stdout)
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("Bootstrap token", result.stderr)

    def test_bootstrap_rerun(self):
        out = render("-f", "chart/example.yaml", "--is-upgrade")
        job = next(o for o in yaml.safe_load_all(out.stdout)
                   if o and o["kind"] == "Job" and o["metadata"]["name"] == "grove-gitea-bootstrap")
        init = job["spec"]["template"]["spec"]["initContainers"][0]
        env = {e["name"]: e["value"] for e in init["env"]}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "config").write_text("installed")
            (root / "accounts").touch()
            for kind in ("admin", "writer"):
                (root / kind).mkdir()
                (root / kind / "username").write_text(env[kind.upper()+"_NAME"])
                (root / kind / "password").write_text("example")
            script = init["args"][0].replace("/credentials/", "./").replace(
                "/tmp/users", "users").replace("/var/lib/gitea/conf/app.ini", "config")
            fake = """gitea() {
              shift 4
              case "$1" in
                list) cat accounts ;;
                create) shift
                  role=writer
                  if [ "$1" = --admin ]; then role=admin; shift; fi
                  echo "$role $2" >> accounts ;;
                *) exit 1 ;;
              esac
            }
            """
            for _ in range(2):
                subprocess.run(["sh", "-ec", fake+script], cwd=root, env=env,
                               timeout=4, check=True)
            self.assertEqual((root / "accounts").read_text().splitlines(),
                             ["admin grove-admin", "writer memory-archivist"])

    def test_bootstrap_is_independent_of_deployment_profiles(self):
        args = ["-f", "chart/example.yaml", "--set-json",
                'operator.agentProfiles={"messaging":{"allow":{"capabilities":[]}}}']
        result = render(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        objects = {(x["kind"], x["metadata"]["name"]): x
                   for x in yaml.safe_load_all(result.stdout) if x}
        self.assertIn(("AgentProfile", "messaging"), objects)
        root = objects["Agent", "shepherd"]["spec"]["definition"]
        self.assertEqual(root["profiles"], [])
        self.assertTrue({"message.send", "delegate:3", "agents.schedule", "agents.manage"}
                        .issubset(root["capabilities"]))
        conflict = render(*args, "--set-json", 'operator.profiles={"messaging":[]}')
        self.assertNotEqual(conflict.returncode, 0)
        self.assertIn("Reserved agent profile name messaging", conflict.stderr)

    def test_custom_grants_are_operator_configuration(self):
        catalog = {
            "capabilities": {"project.read": {"delegable": True}},
            "profiles": {"reviewer": ["project.read", "message.send"]},
        }
        out = render("-f", "chart/example.yaml", "--set-json",
                     "operator.capabilities=" + json.dumps(catalog["capabilities"]),
                     "--set-json", "operator.profiles=" + json.dumps(catalog["profiles"]))
        self.assertEqual(out.returncode, 0, out.stderr)
        deployment = next(x for x in yaml.safe_load_all(out.stdout) if x
                          and x["kind"] == "Deployment" and x["metadata"]["name"] == "agent-operator")
        controller = next(c for c in deployment["spec"]["template"]["spec"]["containers"]
                          if c["name"] == "controller")
        raw = next(e["value"] for e in controller["env"] if e["name"] == "GROVE_CATALOG")
        self.assertEqual(json.loads(raw), catalog)

    def test_backups_are_opt_in_and_keep_the_nas_out_of_the_operator(self):
        flags = ["-f", "chart/example.yaml"]
        def objects(*extra):
            res = render(*flags, *extra)
            self.assertEqual(res.returncode, 0, res.stderr)
            return {(v["kind"], v["metadata"]["name"]): v
                    for v in yaml.safe_load_all(res.stdout) if v}
        off = objects()
        self.assertNotIn("GROVE_BACKUP", json.dumps(off["Deployment","agent-operator"]))
        self.assertNotIn("cronjobs", json.dumps(off["Role","agent-operator"]))
        self.assertFalse(any("persistentvolumeclaims" in r["resources"] and "delete" in r["verbs"]
                             for r in off["Role","agent-operator"]["rules"]))
        self.assertNotEqual(render(*flags, "--set", "backups.enabled=true").returncode, 0)
        cfg = dict(enabled=True, recipients=["age1" + "q" * 58, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI" + "A" * 43],
                   createClaim=True, storageClassName="example-nfs",
                   schedules={"nightly": dict(schedule="0 3 * * *", timezone="Etc/UTC",
                                               retention={"count": 14})})
        cfg["agentSchedules"] = {"example": dict(cfg["schedules"]["nightly"], agentRef="example")}
        cfg["agentSchedules"]["example"]["strategy"] = dict(mode="Differential", milestoneSchedule="0 0 * * 0")
        docs = objects("--set-json", "backups=" + json.dumps(cfg))
        self.assertEqual(len(base64.b64decode(docs["Secret","grove-backup-index"]["data"]["key"])),32)
        self.assertEqual(docs["GroveAgentBackup","example"]["spec"]["strategy"],cfg["agentSchedules"]["example"]["strategy"])
        agent = docs["GroveAgentBackup", "example"]["spec"]
        self.assertEqual(agent["consistencyPolicy"], "Live")
        self.assertEqual(agent["agentRef"], "example")
        self.assertEqual(agent["destination"]["claimName"], "grove-backups")
        self.assertIn("groveagentbackups/status", json.dumps(docs["Role","agent-operator"]))
        rules = docs["Role","agent-operator"]["rules"]
        def verbs(resource):
            return {verb for rule in rules if resource in rule["resources"] for verb in rule["verbs"]}
        self.assertEqual(verbs("groveagentbackups"), {"get","list","watch","create","patch","delete"})
        self.assertIn("delete", verbs("persistentvolumeclaims"))
        self.assertEqual(verbs("grovebackups"), {"get","list","watch"})
        claim = docs["PersistentVolumeClaim", "grove-backups"]
        self.assertEqual(claim["metadata"]["annotations"]["helm.sh/resource-policy"], "keep")
        self.assertEqual(claim["spec"]["storageClassName"], "example-nfs")
        schedule = docs["GroveBackup", "nightly"]["spec"]
        self.assertEqual(schedule["destination"]["claimName"], "grove-backups")
        self.assertEqual(schedule["retention"]["count"], 14)
        pod = docs["Deployment","agent-operator"]["spec"]["template"]["spec"]
        self.assertNotIn("grove-backups", json.dumps(pod["volumes"]))
        controller = next(c for c in pod["containers"] if c["name"] == "controller")
        config = json.loads(next(e["value"] for e in controller["env"] if e["name"] == "GROVE_BACKUP"))
        self.assertEqual(config["recipients"], cfg["recipients"])
        self.assertEqual(config["node"], pod["nodeSelector"]["kubernetes.io/hostname"])
        self.assertEqual(config["image"], controller["image"])
        self.assertIn("cronjobs", json.dumps(docs["Role","agent-operator"]))
        cfg["schedules"]["nightly"]["retention"]["count"] = 0
        self.assertNotEqual(render(*flags, "--set-json", "backups=" + json.dumps(cfg)).returncode, 0)

    def test_idle_override_is_optional_and_bounded(self):
        docs = yaml.safe_load_all(Path("chart/crds/agents.yaml").read_text())
        schemas = {o["spec"]["names"]["kind"]: o["spec"]["versions"][0]["schema"]
                   ["openAPIV3Schema"]["properties"]["spec"] for o in docs
                   if o["spec"]["names"]["kind"] in ("Agent", "WakeDemand")}
        for obj in (schemas["Agent"]["properties"]["runtime"], schemas["WakeDemand"]):
            self.assertNotIn("idleSeconds", obj.get("required", []))
            field = obj["properties"]["idleSeconds"]
            self.assertEqual((field["type"], field["minimum"], field["maximum"]),
                             ("integer", 0, 86400))
            self.assertNotIn("default", field)

    def test_crds(self):
        self.assertEqual(Path("agent-operator/deploy/crds.yaml").read_bytes(),
                         Path("chart/crds/agents.yaml").read_bytes())

    def test_bootstrap_token_and_secret_collisions(self):
        result = render("-f", "chart/example.yaml")
        self.assertEqual(result.returncode, 0, result.stderr)
        objects = {(doc["kind"], doc["metadata"]["name"]): doc
                   for doc in yaml.safe_load_all(result.stdout) if doc}
        data = objects["Secret", "grove-bootstrap"]["data"]
        self.assertEqual(set(data), {"token"})
        self.assertGreaterEqual(len(base64.b64decode(data["token"])), 32)
        pod = objects["Deployment", "agent-operator"]["spec"]["template"]["spec"]
        refs = [v["valueFrom"]["secretKeyRef"] for c in pod["containers"]
                for v in c.get("env", []) if v["name"] == "GROVE_BOOTSTRAP_SECRET"]
        self.assertEqual(refs, [{"name": "grove-bootstrap", "key": "token"}])
        for value in ("bootstrap.secret=grove-gitea-admin",
                      "gitea.secret=openshell-client-tls",
                      "gitea.admin.username=Memory-Archivist"):
            self.assertNotEqual(render("-f", "chart/example.yaml", "--set", value).returncode, 0)

    def test_account_verification(self):
        out = render("-f", "chart/example.yaml")
        job = next(o for o in yaml.safe_load_all(out.stdout)
                   if o and o["kind"] == "Job" and o["metadata"]["name"] == "grove-gitea-bootstrap")
        verify = job["spec"]["template"]["spec"]["containers"][0]["args"][0]
        self.assertEqual(verify, "verify-accounts")

    def test_workload_federation_is_explicit_and_member_scoped(self):
        grant = {"agentUid": "f953ebbc-cb58-4094-b7b8-3b65f6ac6ad0", "member": "tools",
                 "audience": "https://inventory.example.org", "scopes": ["inventory.read"]}
        base = ["-f", "chart/example.yaml"]
        def render_policy(grants, *extra):
            return render(*base, "--set-json", "federation.grants=" + json.dumps(grants), *extra)
        out = render_policy([grant], "--set", "federation.publicOrigin=https://id.example.org")
        self.assertEqual(out.returncode, 0, out.stderr)
        deploy = next(o for o in yaml.safe_load_all(out.stdout) if o and
                      o["kind"] == "Deployment" and o["metadata"]["name"] == "agent-operator")
        env = {e["name"]: e.get("value") for e in deploy["spec"]["template"]["spec"]["containers"][0]["env"]}
        self.assertEqual(json.loads(env["GROVE_FEDERATION_GRANTS"]), [grant])
        self.assertEqual(env["GROVE_FEDERATION_BASE"], "https://id.example.org")
        self.assertNotEqual(render_policy([grant], "--set", "issuer.enabled=false").returncode, 0)
        for bad in [dict(member="companion"), dict(scopes=["*"]), dict(audience="*"), dict(agentUid="reviewer")]:
            self.assertNotEqual(render_policy([dict(grant, **bad)]).returncode, 0)

    def test_existing_issuer_stays_externally_owned(self):
        out = render("-f", "chart/example.yaml", "--set",
                     "issuer.enabled=true,issuer.useExisting=true,"
                     "allowWorkspaceAccess=true,companions.domain=other.svc.cluster.local")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertFalse(any(d and d["metadata"]["name"] == "grove-issuer"
                             for d in yaml.safe_load_all(out.stdout)))
        self.assertIn("secretName: grove-issuer", out.stdout)

    def test_storage_class_selection(self):
        for args, expected in [((), None), (("--set", "storage.className=custom"), "custom")]:
            out = render("-f", "chart/example.yaml", *args)
            self.assertEqual(out.returncode, 0, out.stderr)
            claims = {o["metadata"]["name"]: o["spec"] for o in yaml.safe_load_all(out.stdout)
                      if o and o["kind"] == "PersistentVolumeClaim"}
            for name in ("agent-operator-state", "grove-gitea"):
                if expected is None:
                    self.assertNotIn("storageClassName", claims[name])
                else:
                    self.assertEqual(claims[name]["storageClassName"], expected)

    def test_companion_requires_app_and_bundled_gateway_declares_mtls(self):
        args = ("-f", "chart/example.yaml", "--set", "openshell.enabled=true,companions.domain=grove.svc.cluster.local", "--namespace", "grove", "--api-versions", "agents.x-k8s.io/v1beta1")
        services = yaml.safe_load(Path("codex-proxy/examples/services.yaml").read_text())["services"]
        del services["app"]
        bad = render(*args, "--set-json", "services=" + json.dumps(services))
        self.assertIn("Companions require services.app.target=agent", bad.stderr)
        out = render(*args, "-f", "codex-proxy/examples/services.yaml")
        self.assertEqual(out.returncode, 0, out.stderr)
        cm = next(d for d in yaml.safe_load_all(out.stdout) if d and d["kind"] == "ConfigMap"
                  and d["metadata"]["name"] == "openshell-config")
        self.assertRegex(cm["data"]["gateway.toml"], r"\[openshell.gateway.mtls_auth\]\s+enabled = true")

    def test_agent_service_ports(self):
        args = ("-f", "chart/example.yaml", "--set")
        base = "services.app.target=agent,services.app.access=grove/direct"
        for bad in ("", ",services.app.port=0", ",services.app.port=65536",
                    ",services.app.port=443,services.app.identity=preamble",
                    ",services.app.port=443,services.app.readiness=invalid",
                    ",services.app.port=443,services.app.targetPort=8443"):
            self.assertNotEqual(render(*args, base + bad).returncode, 0)
        out = render(*args, base + ",services.app.port=4719,services.app.readiness=automatic,services.health.target=agent,"
                     "services.health.access=grove/status,services.health.port=8217,services.health.readiness=reported")
        self.assertEqual(out.returncode, 0, out.stderr)
        operator = next(x for x in yaml.safe_load_all(out.stdout) if x and
                        x["kind"] == "Deployment" and x["metadata"]["name"] == "agent-operator")
        env = operator["spec"]["template"]["spec"]["containers"][0]["env"]
        entries = json.loads(next(e["value"] for e in env if e["name"] == "GROVE_SERVICES"))
        self.assertEqual(entries["app"]["readiness"], "automatic")
        self.assertEqual(entries["health"]["readiness"], "reported")
        self.assertEqual({n: d["port"] for n, d in entries.items()}, {"app": 4719, "health": 8217})

    def test_standalone_wake_gateway(self):
        settings = ("wakeGateway.enabled=true,issuer.enabled=true,"
                    "allowWorkspaceAccess=true,companions.domain=other.svc.cluster.local,"
                    "wakeGateway.clientSelectors[0].app=messenger")
        args = ("-f", "chart/example.yaml", "--set")
        out = render(*args, settings)
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o
                for o in yaml.safe_load_all(out.stdout) if o}
        gw = "grove-gateway"
        self.assertIn(("CustomResourceDefinition", "wakedemands.agents.grove"), docs)
        self.assertFalse(any(kind in ("Lease", "WakeDemand") for kind, _ in docs))
        rules = docs["Role", gw]["rules"]
        self.assertEqual([r["verbs"] for r in rules if "agenttrusts" in r["resources"]], [["get"]])
        discovery = [r for r in rules if r["apiGroups"] == ["discovery.k8s.io"]]
        self.assertEqual(discovery, [{"apiGroups": ["discovery.k8s.io"], "resources": ["endpointslices"], "verbs": ["list", "watch"]}])
        disconnects = [r for r in rules if "configmaps" in r["resources"]]
        self.assertEqual(disconnects, [{"apiGroups": [""], "resources": ["configmaps"],
                                        "resourceNames": ["grove-account-revisions"],
                                        "verbs": ["get", "list", "watch"]}])
        self.assertTrue(all(r["verbs"] == ["get"] for r in rules[2:]
                            if r not in discovery + disconnects and "agentruns" not in r["resources"]))
        self.assertEqual([r for r in rules if "agentruns" in r["resources"]],
                         [{"apiGroups": ["agents.grove"], "resources": ["agentruns"], "verbs": ["get", "watch"]}])
        self.assertNotIn("secrets", str(rules))
        self.assertNotIn(("Secret", "grove-gateway-control"), docs)
        self.assertEqual(rules[:2], [
            {"apiGroups": ["agents.grove"], "resources": ["wakedemands"], "verbs": ["get"]},
            {"apiGroups": ["agents.grove"], "resources": ["wakedemands/status"], "verbs": ["update"]},
        ])
        self.assertIn({"apiGroups": ["agents.grove"], "resources": ["wakedemands"],
                       "verbs": ["get", "list", "watch", "create", "update", "delete"]},
                      docs["Role", "agent-operator"]["rules"])
        spec = docs["Deployment", gw]["spec"]
        self.assertEqual(spec["replicas"], 2)
        pod = spec["template"]["spec"]
        self.assertEqual(pod["serviceAccountName"], gw)
        self.assertEqual({v["name"] for v in pod["volumes"]}, {"tls", "trust"})
        self.assertIn("messenger", str(docs["NetworkPolicy", gw]["spec"]["ingress"]))
        self.assertNotIn("messenger", str(docs["NetworkPolicy", "agent-operator"]["spec"]["ingress"]))

    def test_optional_network_clients(self):
        args = ("-f", "chart/example.yaml", "--set")
        settings = "wakeGateway.enabled=true,companions.domain=other.svc.cluster.local"
        default = render(*args, settings)
        self.assertEqual(default.returncode, 0, default.stderr)
        self.assertNotIn("GROVE_NETWORK_", default.stdout)
        self.assertNotIn("name: clients, port:", default.stdout)
        settings += ",wakeGateway.network.enabled=true"
        missing = render(*args, settings)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("network.allowedFrom", missing.stderr)
        out = render(*args, settings + ",wakeGateway.network.tlsSecret=edge-tls,"
                     "wakeGateway.network.allowedFrom[0].podSelector.matchLabels.app=edge")
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = {(o["kind"], o["metadata"]["name"]): o
                for o in yaml.safe_load_all(out.stdout) if o}
        gw, op = "grove-gateway", "agent-operator"
        for name, port, peer in [(gw, 9444, "edge"), (op, 9103, gw)]:
            spec = docs["Service", name]["spec"]
            self.assertEqual(spec.get("type", "ClusterIP"), "ClusterIP")
            rules = docs["NetworkPolicy", name]["spec"]["ingress"]
            self.assertEqual([r["from"] for r in rules if {"port":port,"protocol":"TCP"} in r["ports"]],
                             [[{"podSelector":{"matchLabels":{"app":peer}}}]])
        self.assertIn({"name":"clients","port":443,"targetPort":9444}, docs["Service",gw]["spec"]["ports"])
        self.assertNotIn("portforward", str(docs["Role", gw]))
        self.assertNotIn("edge-tls", str(docs["Deployment", op]))

    def test_optional_cli_downloads(self):
        args = ("-f", "chart/example.yaml", "--set")
        settings = "wakeGateway.enabled=true,companions.domain=other.svc.cluster.local"
        claim = ",wakeGateway.network.downloadsClaim=grove-cli"
        self.assertNotEqual(render(*args, settings + claim).returncode, 0)
        settings += (",wakeGateway.network.enabled=true,wakeGateway.network.tlsSecret=edge-tls,"
                     "wakeGateway.network.allowedFrom[0].podSelector.matchLabels.app=edge")
        self.assertNotIn("GROVE_DOWNLOAD_DIR", render(*args, settings).stdout)
        out = render(*args, settings + claim)
        self.assertEqual(out.returncode, 0, out.stderr)
        pods = {o["metadata"]["name"]: o["spec"]["template"]["spec"]
                for o in yaml.safe_load_all(out.stdout) if o and o["kind"] == "Deployment"}
        self.assertEqual([k for k, p in pods.items() if "grove-cli" in str(p.get("volumes", []))], ["grove-gateway"])
        gw = pods["grove-gateway"]
        self.assertIn({"name": "downloads", "persistentVolumeClaim": {
            "claimName": "grove-cli", "readOnly": True}}, gw["volumes"])
        self.assertIn({"name": "downloads", "mountPath": "/downloads", "readOnly": True},
                      gw["containers"][0]["volumeMounts"])

    def test_operator_oidc_clients(self):
        args = ("-f", "chart/example.yaml", "--set")
        oidc = "operator.oidcProviders.work"
        out = render(*args, oidc + ".issuer=https://login.example.org," + oidc + ".clientId=cli")
        self.assertEqual(out.returncode, 0, out.stderr)
        docs = [d for d in yaml.safe_load_all(out.stdout) if d and d["kind"] == "Deployment"]
        supplied = {d["metadata"]["name"]:json.loads(v["value"]) for d in docs
                    for c in d["spec"]["template"]["spec"]["containers"]
                    for v in c.get("env", []) if v["name"] == "GROVE_OIDC_PROVIDERS"}
        self.assertEqual(supplied, {"agent-operator":{"work":{"issuer":"https://login.example.org","clientId":"cli"}}})
        out = render(*args, oidc + ".issuer=http://login.example.org," + oidc + ".clientId=cli")
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("HTTPS issuer", out.stderr)
