# Codex Proxy

[Architecture decision](PLAN.md) · [Custom resources](deploy/crds.yaml) · [RBAC](deploy/templates/access.yaml)

Codex Proxy is an independent Rust application. It authenticates native clients and connects them to one agent’s existing Codex app-server. **Enrolling someone grants access to the entire agent**, including its thread history and the ability to direct its tools. Use a dedicated agent when that scope is too broad.

## Installation

Build from this directory. Publish the image separately and use its registry digest in the Grove service catalog.

```sh
docker buildx build --platform linux/arm64 --load -f Containerfile -t codex-proxy:local .
```

Use a [Grove deployment](../docs/contracts.md#companions) with the generic `kubernetesApi` companion option. Install the proxy package for a registered Agent before attaching the companion. For example, with the `tool-eval` Agent and a companion named `multiplayer`, run

```sh
CONTEXT=default NAMESPACE=grove ./install tool-eval multiplayer
```

The installer creates the CodexAccess CRD and per-agent RBAC. The proxy watches the Agent's signing registration, GroveRoleBindings and GroveGroups. Grant writers and Agent label editors control access.

## Enrolling users

Enroll a Grove device for each person. Give the target Agents a label such as `team: development`. Grant the participant role using a namespaced binding.

```yaml
apiVersion: agents.grove/v1alpha1
kind: GroveRoleBinding
metadata: {name: development-chat}
spec:
  subjects: [{group: developers}]
  role: codex-proxy.grove/participant
  selector:
    matchLabels: {team: development}
  metadata:
    provider: {local: example-model}
```

For a single user, choose one of the following commands to add or remove a binding.

```sh
grove proxy access grant bob --selector team=development --provider example-model
grove proxy access revoke bob --selector team=development
```

Give each person one applicable participant binding per Agent. Use the same inference provider per person across the deployment. For an external provider set `provider: {host: models.example.org, model: example}`. Put the provider key in OpenShell.

Supply a workload Secret containing `tls.crt`, `tls.key` and `signing.key`. The TLS certificate must cover the client-facing hostname. Use a distinct raw 32-byte Ed25519 signing seed per workload. Pipe the seed from the credential store to this command to derive the public key.

```sh
python3 -c '
import base64, sys
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
key = Ed25519PrivateKey.from_private_bytes(sys.stdin.buffer.read())
print(base64.b64encode(key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)).decode())
'
```

Use `kubectl --context default -n grove get agents.agents.grove tool-eval -o jsonpath='{.metadata.uid}'` to find the Agent UID. Apply a CodexAccess object named with that UID in the same namespace.

```yaml
apiVersion: codex-proxy.grove/v1alpha1
kind: CodexAccess
metadata: {name: "<Agent UID>"}
spec:
  agent: "<Agent UID>"
  publicKey: "<base64 Ed25519 public key>"
```

Recreating an Agent changes its UID. Issue a registration and RBAC for the new UID. Participant bindings automatically apply to matching labels. The proxy checks active sessions when its directory watches change and checks each incoming client request. An idle session does not poll. A local signing file change is checked on the next request or watch update. On watch loss the proxy denies access. Changes to the relevant binding or group disconnect a connected participant. Account suspension prevents token issuance. Remove the binding to disconnect an active client.

## Workload configuration

Configure [the multiplayer service](examples/services.yaml) in the Grove Helm values. Set the TLS host, CA, image digest, per-agent Secret and remote Codex version. The gateway forwards the signed grant because the service requests `identity: preamble`.

Keep the `app` entry in the service catalog. The companion uses it to reach
the harness. Selecting only `multiplayer` on the Agent keeps that endpoint
private. The example harness requires a signed companion token on that
listener. Use a separate Agent with `services: [app]` for direct chat.

For the bundled gateway in namespace `grove`, set `companions.domain` to
`grove.svc.cluster.local`, `allowWorkspaceAccess` to true and `wakeGateway.enabled`
to true. Supply the Kubernetes Service and API endpoint addresses and ports
in `companions.kubernetesApiEndpoints` for the cluster's network policy.
See [companion networking](../docs/contracts.md#companions).

The [Agent custom resource](examples/agent.yaml) selects `spec.services: [multiplayer]`. Set the owner UID and adjust the name, labels and instructions before creating it. Enable the wake gateway and install the proxy RBAC before connecting. Grove automatically registers the agent. The service catalog belongs to the Grove release. The [CodexAccess CRD](deploy/crds.yaml) records the proxy's signing registration.

Reconcile the deployment's inference router whenever participants, labels, providers or workload public keys change. Route configuration belongs to the deployment. See [Grove authorization](../docs/access.md) for the grant format and revocation behavior.

## Connecting and sharing

Use a Grove live chat profile with via set to proxy, companion set to multiplayer, the server name and a trusted CA file. The CLI requests a signed human token from the operator and opens a Kubernetes port-forward. Use `grove --identity dev --codex shared-coding` to launch the stock TUI or `--chat` for the Grove pane.

For an existing TLS tunnel, native Codex can consume the same [service grant](../docs/wake-gateway.md#client). Set the endpoint to a hostname covered by the proxy certificate and trusted by the client.

```sh
CODEX_PROXY_TOKEN="$(grove token shared-coding --service multiplayer)" codex --remote wss://collab.example.org:443 --remote-auth-token-env CODEX_PROXY_TOKEN
```

The proxy opens a fresh WSS connection per client, validates the application certificate with `GROVE_CA` and sends its own `GROVE_WORKLOAD_TOKEN` in `X-Grove-Workload-Token`. The harness must verify the [run identity](../docs/contracts.md) and expected companion subject before upgrading. It returns `X-Grove-Workload-Verified: 1` on success. The proxy refuses to relay without that acknowledgement. Client authorization ends at the proxy. Keep both credential headers out of logs.

The Cloud Services Codex harness reserves the companion name `multiplayer`. When present, the harness accepts only `companion/multiplayer` on the network and connects over a private Unix socket to Codex. Use the proxy profile for Grove on these agents. Direct connections and Messenger require a separate agent without this companion.

The proxy supports native text chat, thread creation, history, resumption, steering and initiator interruption. It rejects conflicting starts, client overrides of runtime policy, arbitrary filesystem calls, direct command execution, login changes and approval responses.

The proxy requests `codex-shared` and signs the initiating user, provider assignment, Agent UID, thread and a fresh nonce. Steering preserves the initiator’s identity. The router checks the signature and assignment and strips client metadata before forwarding. **The initiating user’s provider receives the shared conversation and tool context.** Choose providers trusted by everyone on the workload.

Use one replica per component. The router binds a signature to the first observed turn ID in a bounded in-memory cache. Eviction or restart loses that replay protection. Losing the proxy’s upstream connection mid-turn can leave the thread busy until completion or proxy restart.

## Verification

Run `cargo test --locked` and `./verify.sh`. The ignored integration tests require a compatible external inference router.

## Grove CLI invitations

For a separately reachable endpoint, `grove proxy invite bob shared-coding --endpoint wss://collab.example.org --ca ca.pem > bob.json` packages the endpoint, public CA and Agent UID. The invitation grants no permissions. Only trust invitations from a verified administrator. Set CODEX_PROXY_TOKEN to the short-lived Grove grant and run `grove proxy join bob.json --check`.

## Desktop over SSH

The companion watches the `AgentTrust` named for its configured Agent UID and the shared account revision ConfigMap. Install the companion Role from `deploy/templates/access.yaml` for each Agent. The Role limits trust listing and watching to that UID. A missing or mismatched trust resource prevents access.

Set `identity: preamble` and `options.codexVersion` (the remote CLI version, for example `"0.160.0"`) on the multiplayer catalog entry. Provision an independent OpenSSH Ed25519 private host key named `ssh_host_ed25519_key` in the existing per-agent store Secret. Share the SHA256 fingerprint with participants over a trusted channel. Keep it stable across sleeps. Each agent needs its own pinned host identity.

After the administrator grants participant access, configure the [Grove gateway](../agent-tui/README.md#connect-without-kubernetes) and sign in. For example, with a registered SSH public key, run the following on the coworker's machine.

```sh
grove login ssh ~/.ssh/id_ed25519.pub
grove plugin mpai ssh-fingerprint reviewer
```

Compare the fingerprint with the administrator's copy if you have one. On Unix, run this once per agent to let OpenSSH record the host key.

```sh
grove plugin mpai ssh-trust reviewer
```

This trusts the configured Grove gateway for initial discovery. The plugin uses the same service transport as `grove connect` and can wake the agent. It obtains the Ed25519 fingerprint, then opens a second connection through Grove. An isolated OpenSSH invocation uses a one-time askpass helper to confirm the fingerprint, runs the proxy's `codex --version` check and verifies the saved entry in `~/.ssh/known_hosts`. A changed key requires manual review. Renewing a Grove session does not change the host key.

The default service is `multiplayer`. Pass the same `--service NAME` to the plugin and ProxyCommand for a different service. The host alias uses `AGENT.grove.invalid`. Use `grove plugin mpai ssh-fingerprint reviewer --known-hosts` for the OpenSSH entry if managing pins separately.

Add this entry to `~/.ssh/config`.

```sshconfig
Host reviewer
    HostName reviewer.grove.invalid
    User grove
    ProxyCommand grove connect reviewer --service multiplayer
    ConnectTimeout 120
    StrictHostKeyChecking yes
    IdentityAgent none
    IdentityFile none
    IdentitiesOnly yes
    ForwardAgent no
    ClearAllForwardings yes
    ControlMaster no
    ControlPath none
    BatchMode yes
```

Verify `ssh reviewer codex --version`, then enable the alias in Desktop and select the agent workspace. Desktop 26.1218.51550 uses separate SSH connections to check the CLI version, bootstrap and open the app-server channel. The adapter acknowledges bootstrap for the existing agent process. It never executes the supplied shell text. Only the authenticated preamble enables SSH user `grove`. The SSH username carries no participant identity.

For gateway connections the proxy waits up to five seconds for a verified workload WebSocket before acknowledging the preamble. If startup is still in progress the gateway can retry the service handshake. The proxy rechecks access before acknowledging and hands that same upstream connection to the WebSocket or SSH session. SSH version and bootstrap checks also wait for readiness.

SSH and WebSocket callers use the same multiplayer service grant and share one turn ledger. The SSH interface provides no shell, file transfer or port forwarding. Operations outside the multiplayer policy can fail in Desktop. Desktop startup command formats may change across versions.
