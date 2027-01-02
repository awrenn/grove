# Direct MCP over dedicated OpenShell supervisors

Each agent calls its own tools over HTTPS.

```text
agent → outbound supervisor → ClusterIP Service on 9443
      → dedicated tools supervisor → loopback HTTP on 8787
```

The run worker subscribes to sandbox changes before starting the agent. As
soon as OpenShell exposes the matching physical sandbox, the worker can
start both tools sandboxes while the agent is still starting. The launches
share the deployment's sandbox concurrency limit. A single available slot
allows serial startup. Cleanup waits for all outstanding creates for that
workload. If early discovery fails, normal bootstrap retries by name and
checks the physical identities before reusing any created sandbox.

During AgentRun startup the operator checks the pinned revision, provider
grants, effective policies, sandbox IDs and home binding. It verifies the
OpenShell application endpoint before allowing the paired supervisor to
connect. Keep supervisor ingress denied by default from pod startup.
A DNS answer alone does not establish readiness. Retry transient failures.

Kubernetes owns the live route through a Service and NetworkPolicy tied
to the tools Sandbox. During teardown the operator revokes the peer's
ingress and deletes the sandbox. Policy updates may leave existing
connections open until the sandbox exits. There is no continuous audit of
changes to a running sandbox's grants. Each additional tools adapter has
its own sandbox and route.

The operator handles archive enrollment, directory mirroring and the
Prometheus endpoint on port 9098. With metrics configured, the controller also receives network access to port 9443
for HTTPS statistics collection. This is a trusted client with network reach to
the entire listener. Kubernetes NetworkPolicy cannot restrict an HTTP path.

## Installation

[Example values](../chart/example-direct-mcp.yaml) target a fresh namespace named
`grove` with the bundled OpenShell chart. Use a dedicated namespace with trusted
pod labels, a CNI enforcing NetworkPolicy and no other ingress grants on the
supervisor application port. Reserve namespace administration for trusted users.
The wildcard application certificate covers all Service names in this namespace.
Treat the supervisors and their CA as trusted infrastructure.

```sh
helm template grove chart --namespace grove --api-versions agents.x-k8s.io/v1beta1 \
  -f chart/example.yaml -f chart/example-direct-mcp.yaml
```

Set both application domains to `<namespace>.svc.<clusterDomain>`. Use a workspace
starting with a letter and at most 19 characters. Use the HTTPS-aware harness
image. Keep readable service names, dedicated supervisors, application port 9443,
and gateway-mediated application routing disabled. The gateway must load the
application CA through `openshell.supervisor.network.additional_ca_bundle`.
Only the public CA belongs in the ConfigMap. The HTTPS client inside the agent
must trust OpenShell's egress CA. Keep certificate verification enabled.

For an external OpenShell installation, verify those prerequisites independently.
The chart cannot verify its effective configuration. Ensure supervisor ingress
is isolated before starting any runs. A Service selects the tools supervisor by
physical sandbox ID and role. The agent policy permits only inventory reads and
MCP posts to the assigned host. A mismatched hostname fails admission.

Drain existing clients before changing a listener domain or rotating application TLS. A domain change affects
other applications served by those supervisors as well.

## Live acceptance checks

Start two agents with different tool inventories using the deployment's normal
run mechanism. Check inventory and a harmless tool call for each. From each
agent, repeat both requests against the other authority and require denial.
Confirm an unrelated pod cannot reach either listener. Restart the operator
and check continuity, then retire one pair and verify that only its Service and
policy disappear. Confirm the other run can still call its own tools.

The bundled example projects the CA into a nested ConfigMap directory so the
final path component is a regular file. OpenShell rejects a symlink at that
component. The gateway service account needs namespace-scoped ConfigMap
`get` and `create` to materialize immutable CA bundles for the supervisors.
The bundled chart supplies this Role when it manages OpenShell RBAC.

For a planned change from an existing application domain, set
`companions.rotateFromDomain` to the exact current domain for that upgrade.
This replaces the generated CA and listener certificate. Omit it on subsequent
upgrades. Existing TLS managed outside the chart must be rotated separately.
