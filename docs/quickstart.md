# Run your first Grove agent

This walkthrough uses a disposable Kubernetes cluster, the bundled OpenShell gateway and Gitea, and an example Codex agent. The goal is one completed run with a visible answer. No public ingress or multiplayer proxy is required.

## Prepare the cluster and workstation

- Install the Agent Sandbox controller and CRDs. Check that your cluster serves `agents.x-k8s.io/v1beta1` or `v1alpha1`. Use a CNI that enforces NetworkPolicy, cluster DNS and a default StorageClass for filesystem PVCs. The example uses a trusted internal network for Gitea.
- Choose a Linux worker and an image registry it can pull from. The commands below assume the build host and worker have the same architecture. Cross-build instructions are in [Installation](../README.md#installation).
- Use Helm 3.19, kubectl, Docker with BuildKit, Rust and jq. Run the commands from the checkout root in one Bash session.
- Supply a model endpoint that supports the Responses API. The example assumes an internal endpoint without a key. For provider credentials follow [inference configuration](contracts.md#inference). Keep actual credentials out of values and prompts.

```bash
set -euo pipefail
ctx=$(kubectl config current-context)
echo "$ctx"
kubectl --context "$ctx" api-resources --api-group=agents.x-k8s.io
kubectl --context "$ctx" get nodes
kubectl --context "$ctx" get storageclass
```

Confirm this is the intended cluster and that the `grove` namespace is unused.

## Build and configure

Set `REGISTRY` to a repository prefix you can publish to. These commands publish only the three images needed by this example.

```bash
export REGISTRY=registry.example.org/grove
export VERSION=0.1.0
docker build -f agent-operator/Containerfile -t "$REGISTRY/operator:$VERSION" .
docker build -f tools/Containerfile -t "$REGISTRY/tools:$VERSION" .
docker build -f examples/codex/Containerfile -t "$REGISTRY/codex:$VERSION" examples/codex
for image in operator tools codex; do docker push "$REGISTRY/$image:$VERSION"; done
make install
export PATH="$HOME/.local/bin:$PATH"
site=$(mktemp -d)
cp chart/example.yaml "$site/site.yaml"
cp examples/codex/values.yaml "$site/codex.yaml"
echo "$site"
```

Edit `site.yaml` in the printed directory. Set `node` to the worker's Kubernetes hostname label. Set `operator.image` and `tools.image` to the images you pushed. Leave bundled Gitea enabled. Edit `codex.yaml` and set `agent.image`, `inference.model` and `inference.baseUrl`. Update the inference network rule to match the endpoint host, port, protocol and path. The Codex overlay overrides the agent image in the site file.

## Install and enroll

```bash
helm upgrade --install grove ./chart --kube-context "$ctx" -n grove --create-namespace \
  -f "$site/site.yaml" -f "$site/codex.yaml" --set openshell.enabled=true \
  --wait --timeout 10m
client=(grove --context "$ctx" -n grove)
GROVE_BOOTSTRAP_SECRET="$(kubectl --context "$ctx" -n grove get secret grove-bootstrap \
  -o jsonpath='{.data.token}' | base64 -d)" "${client[@]}" identity init --username administrator
"${client[@]}" identity status
```

Use a fresh CLI identity for this cluster. The first enrollment creates the administrator. Stop if enrollment needs approval or the reported account differs. See [credentials](../README.md#credentials) for existing installations.

## Ask a question

Choose an unused name. Save the returned IDs and submit only once. A model invocation may incur provider charges.

```bash
agent=$("${client[@]}" agent request '{"action":"create","name":"hello","labels":{},"instructions":"Answer briefly without using tools."}' | jq -er .uid)
run=$("${client[@]}" agent request "$(jq -cn --arg uid "$agent" \
  '{action:"run",name:"hello",uid:$uid,task:"What is 7 times 6?"}')")
echo "$run"
query=$(jq -cen --arg uid "$agent" --argjson run "$run" \
  '{action:"runStatus",name:"hello",uid:$uid,runName:$run.name,runUid:$run.uid}')
"${client[@]}" agent request "$query"
```

If `terminal` is false, wait a few seconds and repeat only the last line. Look for `phase` equal to `Succeeded` and an answer of 42 in `result`. If the run stalls, inspect `kubectl --context "$ctx" -n grove get pods` and check the model endpoint and network rule. The [access guide](access.md#agent-api) covers scheduling and suspension.

To remove this agent, use its original UID. This does not erase retained history. The chart retains state and credentials across Helm uninstall. Dispose of the test cluster after the trial if you want to discard all data.

```bash
"${client[@]}" agent request "$(jq -cn --arg uid "$agent" '{action:"delete",name:"hello",uid:$uid}')"
```
