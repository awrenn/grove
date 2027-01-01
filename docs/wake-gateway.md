# Connecting to an agent service

The Grove gateway listens on TCP 9443 with server-authenticated TLS. The signed token selects one immutable Agent UID and one service. Clients cannot override the destination. A valid connection wakes an OnDemand agent and holds the whole agent, including its companions, until the connection closes. An idle desktop connection can keep the agent running indefinitely.

A [schedule-aware harness](contracts.md#scheduled-invocations) can execute a scheduled task while a user stays connected. Grove defers idle retirement during that task. Further ticks follow the agent queue. When the active harness lacks support or has a different pinned revision, the normal queue and capacity rules apply.

## Network clients

Network access is disabled by default. Add these settings to the gateway deployment below. Supply a Kubernetes TLS Secret for the client-facing hostname and choose the permitted ingress peers. This example allows a same-namespace TCP ingress pod.

```yaml
wakeGateway:
  enabled: true
  network:
    enabled: true
    tlsSecret: grove-edge-tls
    allowedFrom:
      - podSelector:
          matchLabels:
            app: private-ingress
```

The chart keeps both Services at ClusterIP. Route TCP with TLS passthrough to `grove-gateway:443` (pod port 9444). The external listener accepts Grove frames and HTTP/1.1 over TLS. Use a private network or a restricted ingress with connection and rate limits. Enrollment can create pending requests before authentication. Restart the gateway pods after replacing the TLS Secret.

- Agent connections use the existing service grant and admission path on the gateway.
- For control traffic the gateway connects to the private operator listener on TCP 9103 and verifies the operator using the issuer CA. The operator authenticates certificate connections with end-to-end mutual TLS inside the relay. [Human sessions](human-login.md) use a bearer token over the two TLS connections. With an existing issuer, its certificate must cover the operator Service DNS name and the grove-issuer ConfigMap must contain ca.crt.
- Enrollment and root authentication accept requests before session issuance. New accounts require administrator approval. First administrator bootstrap stays on the loopback enrollment listener. The gateway cannot select an arbitrary destination or forward the administrative event feed.

### Public onboarding

Anyone who can reach the network listener can read the bundled [Agent Skills](https://agentskills.io/specification) without a Grove account. The gateway implements the [discovery draft v0.2.0](https://github.com/cloudflare/agent-skills-discovery-rfc) for individual Markdown files. It handles GET and HEAD locally. Fetching a skill never opens a session or wakes an agent.

```sh
curl -fsS https://grove.example.org/.well-known/agent-skills/index.json
curl -fsS https://grove.example.org/.well-known/agent-skills/grove-download/SKILL.md
```

Add each public skill under [skills/](../agent-operator/controller/src/human/gateway/skills/) in its own named directory. Add the directory name to [the public catalog](../agent-operator/controller/src/human/gateway/skills/catalog.txt) and rebuild the operator image. The gateway derives the description, URL and SHA-256 digest from the embedded file. Keep all content suitable for anonymous readers.

### Optional CLI downloads

Run [Build Grove CLI downloads](../.github/workflows/grove-cli.yml) manually for a reviewed revision. The workflow produces one artifact per OS and architecture. Linux uses musl with no dynamic library dependencies. Windows links the CRT statically and uses Windows system DLLs. macOS uses system libraries. Some features invoke external tools, including OpenSSH for SSH login.

Extract the selected executables to the root of a dedicated, immutable volume. Keep their artifact filenames, for example `grove-x86_64-unknown-linux-musl` and `grove-aarch64-pc-windows-msvc.exe`. All gateway replicas must be able to mount the claim. Set `wakeGateway.network.downloadsClaim` to its name in the release namespace. Use a new claim name per release so the pods reload the index. Leave the setting empty to disable both the index and the downloads.

```sh
curl -fsS https://grove.example.org/downloads/index.json
```

The gateway reads only the six recognized filenames and requires at least one regular, nonempty executable when configured. Each entry in `binaries` contains the Rust target, URL, byte size and SHA-256 hex digest. Compare the downloaded bytes with that digest before installation. The checksum detects transfer errors. It does not independently attest to the publisher. Sign or notarize releases according to your distribution policy before provisioning the volume.

### Enrollment checks

See [CLI enrollment](../agent-tui/README.md#connect-without-kubernetes). To exercise the local gateway and operator with a real CLI and an in-memory cluster fixture, run from the repository root.

```sh
cargo build --locked --manifest-path agent-tui/Cargo.toml -p grove
GROVE_TEST_CLI="$PWD/agent-tui/target/debug/grove" cargo test --locked --manifest-path agent-operator/controller/Cargo.toml network_cli_enrollment -- --ignored
```

## Deployment

Configure the dedicated OpenShell supervisor application listener, TLS and ingress isolation described in [contracts](contracts.md). Include the following Helm values with the issuer settings. Set client pod labels for network access. An empty client selector list allows no ordinary ingress.

```yaml
services:
  app:
    target: agent
    port: 4500
    identity: none
    access: grove/direct
  dashboard:
    target: agent
    port: 8080
    access: grove/dashboard
  review:
    target: companion
    identity: preamble
    access: review.example.org/member
    image: registry.example.org/reviewer:1
    host: review.example.org
    port: 443
    targetPort: 8443
    ca: |
      <PEM trust bundle>
wakeGateway:
  enabled: true
  replicas: 2
  idleSeconds: 300
  clientSelectors:
    - app: messenger
```

With the gateway enabled, the operator automatically registers each enabled Agent that selects at least one valid service. Direct and companion services both qualify. The serving revision determines the selection while a run is active. No Helm upgrade is required to add agents. Users still need a grant for the selected service.

The operator creates a namespaced `WakeDemand` named `grove-demand-<agent UID>` with an Agent owner reference. Suspension or removing the last service from the serving configuration removes the registration. Kubernetes garbage collection handles agent deletion. Recreating an Agent under the same name gives it an independent registration. Inspect registrations with `kubectl get wakedemands.agents.grove -n <namespace>`. Apply the CRDs from the matching chart before upgrading the deployment.

The deployment owns each port. An Agent selects service names only. For example, to expose a Codex endpoint and a separate HTTP dashboard, use the following Agent spec fragment.

```yaml
spec:
  services: [app, dashboard]
  runtime:
    sleepPolicy: Inactive
    idleSeconds: 60
```

Set `spec.runtime.sleepPolicy` per agent. When omitted, `mode: Persistent`
selects `Never` and `mode: OnDemand` or an omitted mode selects `Disconnected`.

| Policy | Resident behavior |
| --- | --- |
| Never | Keep the resident running without clients. Scheduled work can still take the slot. |
| Disconnected | Start the timer when the last client leaves. Queued work can end this grace period early. |
| Inactive | Start the timer when the harness reports no active turns. A busy report cancels the timer. Expiry closes connected clients too. |

`idleSeconds` accepts 0–86400 seconds. Zero permits immediate retirement.
Omit it to inherit `wakeGateway.idleSeconds` (default 300). One-shot runs
are unaffected. A new connection always requests a wake, so clients with
automatic retries can repeatedly wake an inactive agent.

`Inactive` requires a harness that [reports activity](contracts.md#activity).
If the harness never reports, Grove keeps the running resident awake.
The operator stores activity per run and checks it again before retirement.

For disconnect handling the operator copies the override to the agent's `WakeDemand`. A change
applies to subsequent disconnects, including existing connections. It
preserves an idle deadline already recorded on a clean disconnect. If a
gateway disappears, the grace period follows the last holder's lease expiry.

### Agent-hosted endpoints

For `target: agent`, `port` is the TCP destination on sandbox loopback (1–65535). The workload must start a listener on each chosen port. Selecting a service does not start an HTTP server for it. Agent service names must start with a lowercase letter, contain only lowercase letters, digits and single hyphens, end in a letter or digit, and fit in 19 characters. Unknown or repeated selections and duplicate loopback ports fail admission.

Grove registers `app` as the default OpenShell endpoint. Other services use their catalog names. Each has its own application hostname on the same supervisor TLS listener. Grove checks the workspace, sandbox, name, port and application domain before publishing a run-owned Kubernetes Service. The [active revision](agent-revisions.md) supplies the listener map until the run retires. Removing a selection affects the next execution. Revoke the access grant to withdraw authorization during a run.

**Use HTTP or WebSocket clients for agent-hosted services.** Start with an HTTP request inside the admitted stream. Set Host to the authority returned in the gateway reply. OpenShell checks the authority against the TLS server name and handles the HTTP upgrade. SSH, arbitrary TCP, nested TLS and a binary identity preamble are unsupported on this path. A malformed first request may receive an HTTP error or a disconnect after admission. Gateway admission alone does not guarantee the application is ready. Retry only safe operations before submitting work.

Agent-hosted services default to `readiness: automatic`. To wait for the harness, configure the service in Helm and update the CRDs before rolling out the operator.

```yaml
services:
  app:
    access: grove/direct
    target: agent
    port: 4500
    readiness: reported
```

Use this mode only with a persistent harness that implements [runtime readiness](contracts.md#service-readiness). Inspect `AgentRun.status.readyServices` for the names explicitly reported ready. Do not combine reported readiness with `readyOnEvents: true`.

For gateway-only access, Grove creates the Service and ingress policy while the harness starts. Agent-hosted Services always use the port name `app`, regardless of readiness mode. Its presence and the readiness of its endpoints do not authorize connections. The gateway requires the requested service in the active run's status before dialing and rechecks it before admission. An `unready` report blocks new admissions once reflected in status. Existing connections remain open.

Services shared with direct clients wait for the harness report before publication. Companion pods can initialize concurrently, but Grove waits for their private `app` upstream before publishing companion Services.

For a persistent runtime that opens its authenticated `events` stream only after the listener is usable, set `services.app.readyOnEvents: true` on the agent-hosted service. Grove defers publication until the first subscription from the same run, sandbox and process. Reconnecting the delivery stream leaves the Service in place. This is a startup signal only. Leave the setting off for runtimes that subscribe early or do not use delivery events. The setting defaults to false and is pinned in the AgentRevision.

### Companion endpoints

For `target: companion`, `port` is the TLS Service port and `targetPort` is the companion listener. This path supports opaque streams such as SSH. Select `identity: preamble` when the companion needs the signed caller identity. A companion uses the private `app` endpoint, so include its definition in the deployment catalog. An Agent selecting only `review` does not grant callers direct access to `app`.

NetworkPolicy covers the supervisor's shared listener. Treat clients with network access to that listener, including companions, as trusted for all of its application hostnames unless each backend verifies its own caller. For clients entering through Grove, the gateway pins the service using the signed grant. Check the workload's own access policy before selecting both direct and companion access.

Grant each identity exactly one matching GroveRoleBinding for the selected service's access role. The gateway receives only public trust data, a server certificate, and scoped Kubernetes API access. At each authorization check it reads one `AgentTrust` by Agent UID, verifies the controller owner and signed claims, and checks the key and token ID. It also reads the resource version of `grove-account-revisions` to confirm the local account watch is current. Missing trust or an account watch behind that version blocks admission. The operator also publishes each key set at `/agents/{uid}/jwks`. The gateway never calls the operator to authenticate, route or exchange a token.

## Client

The CLI requests a grant for one agent UID and service. A grant issued through a [Grove session](human-login.md) expires at exactly the same time as that session. Direct device mTLS requests receive a 24-hour grant.

In Kubernetes mode, the CLI discovers the gateway CA and opens a port-forward. The client shuffles the distinct ready gateway pods for each connection. It allows five seconds per pod for port-forwarding and TLS, then tries the next pod on failure. If the gateway admission reply is lost, the CLI stops. After confirmed admission, the Codex client can open a fresh connection with the same grant when the application is still starting. The chart creates no external ingress. Use `grove connect reviewer --service review` for a binary stdin/stdout stream. Diagnostics go to stderr. Grants can survive sleep and run replacement. The CLI never replays application data after disconnect.

### Cold starts

The gateway can complete TLS to an OpenShell listener before the application starts. A direct WebSocket upgrade may then receive HTTP 502. Grove retries transient WebSocket failures with exponential backoff and jitter during [Codex startup](../agent-tui/README.md#live-codex-chat). Raw `grove connect` streams have no application-level retries.

A companion using the preamble can delay its acknowledgement until its upstream is ready. The gateway allows six seconds for TLS and the preamble together. On failure it rechecks the route and tries again while holding demand within the original admission deadline. The multiplayer companion authenticates the user and opens a verified upstream WebSocket before acknowledging. This keeps the client's first WebSocket upgrade or SSH handshake on one connection.

### Stream contract

1. Verify gateway TLS against the host and CA in the grove-gateway ConfigMap. Send ASCII `GRV1`, one flag byte (0 for demand, 1 for a passive observer), a big-endian unsigned 16-bit byte count and the signed token without a prefix (32 to 8192 bytes). Use `grove token AGENT --service SERVICE` to issue it. Observers cannot wake agents.
2. The gateway validates the token, pins the run and verifies the service TLS certificate. With `identity: none` (default) the service receives only application bytes. Restrict network access to authorized clients. With `identity: preamble` the service receives the same frame with flag 0. Verify the token against the service name, agent UID, public keys, revisions and [access policy](access.md). Reply with one byte 0x01 after acceptance. Never log the token.
3. The gateway sends the caller byte 0x01 followed by a big-endian unsigned 16-bit length and the selected TLS authority (host and port, up to 320 bytes). Clients using HTTP can set Host from this value. A disconnect before the complete reply means admission failed.
4. Application bytes flow unchanged in both directions until closure or fencing. Neither the operator nor the gateway parses application frames.

Use `grove token reviewer --service app --json` to capture the token, jti, kid and expiry privately. An enrolled administrator can run the following commands with the corresponding identifiers.

```sh
grove revoke-token reviewer JTI
grove rotate-key reviewer
grove revoke-key reviewer KID
```

The operator keeps private signing keys and token revocations in its SQLite database. Each Agent owns a namespaced `AgentTrust` named for its immutable UID. Only the operator should have permission to write these resources. Users continue to create and edit Agents as before. Recreating an Agent under the same name gives it a fresh identity.

The operator provisions trust during reconciliation. Token requests fail until trust is ready. A token request reads the active key without publishing anything. Rotation retains the previous public key for 25 hours. Emergency key revocation removes the selected key. Management commands confirm publication before reporting success. If publication fails, the operator retries for that UID. Until the update reaches Kubernetes, gateways can still accept previously issued credentials under the last published policy.

The operator watches trust metadata and repairs missing resources from SQLite. Preserve the operator database across upgrades. Startup and watch recovery can visit all agents, with trust metadata listed in pages of 500 and up to eight concurrent background publications. Each agent's unexpired keys and revocations must fit in one Kubernetes object. Account changes still publish a shared account revision map.

For upgrades, apply the updated CRDs first. Coordinate the operator, gateway, Codex Proxy and their RBAC updates in one maintenance window. The operator removes the old key catalog from the account ConfigMap. Older readers lose access when that happens. Allow time for initial trust publication before admitting traffic.

The gateway checks the grant before acquiring demand and again before admitting the stream. Expiry, token or key revocation, binding edits and group changes affect new admissions. They do not end an established gateway stream. A service can enforce its own policy, including on direct connections. The Codex proxy has independent live access checks.

## Disconnect a user

An administrator can run `grove users disconnect alice` to close Alice's gateway streams across agents and invalidate her previously issued grants. Alice can use her enrolled device to request a new grant if still authorized. Use `grove users suspend alice` to also block new grants. Account suspension, resumption and device revocation (including replacement during renewal) advance the same account revision. Use an explicit disconnect after removing access through a binding or group if existing streams must end. Disconnecting a user does not cancel work already submitted.

Each replica watches only the named `grove-account-revisions` ConfigMap for user disconnects. It compares the published revision to each affected stream's admission revision locally. Publication is asynchronous with respect to closing sockets. During a watch outage existing streams remain open subject to demand fencing. Reconnecting or relisting picks up missed revisions. A successful command confirms publication, without waiting for each gateway. Trust the namespace administrators who can change this directory and the route resources.

## Standalone coordination

1. Validate the bearer, enrollment, service, binding and current authorization revisions before acquiring demand.
2. Each gateway replica adds a unique connection holder to `WakeDemand.status` using Kubernetes resourceVersion. Its Role permits reading registrations and updating only their status. The operator shares one namespace watch across all registrations, schedules expiry on its reconciliation queue and checks demand again before idle retirement.
3. Discover the run-owned Service, verify the resident AgentRun, open upstream TLS and complete the configured identity exchange. Revalidate authorization and the pinned route before admitting the caller.
4. The operator can be offline while an existing resident accepts connections with valid credentials. A sleeping agent needs reconciliation. Losing a gateway replica disconnects its own sockets. Both replicas use the deployment node selector and share its failure domain.
5. A holder has a 60-second deadline and renews every 20 seconds. The gateway stops relaying on renewal failure before expiration using a 45-second monotonic limit and a 10-second wall-clock margin. Clients should wait for the complete admission reply before sending application data. If the client disconnects while awaiting admission, the gateway cancels the pending connection and releases its holder without extending the idle deadline. Other holders keep their own deadlines. After a successful admission, disconnecting starts the normal idle period. After a crash, allow the remaining holder lifetime plus idleSeconds. Expired entries may remain visible until the next write.

When a report is pending, the gateway watches the owning AgentRun by name from the resource version it just checked. Changes trigger a fresh route lookup. A five-second deadline bounds each watch. If the watch fails, the gateway falls back to the endpoint wait. The gateway Role grants namespace-wide AgentRun `get` and `watch`. Each request watches only its selected run.

Each gateway replica shares one namespace-scoped EndpointSlice list/watch across connections, filtered to `workloads.grove/run`. A ready endpoint for the requested Service triggers a fresh route lookup. Kubernetes RBAC permits listing and watching EndpointSlices throughout the namespace. The gateway never uses an address from the watch for routing. A one-second fallback covers watch gaps. Stalled TCP attempts get 200 ms initially, doubling up to six seconds. A timeout triggers fresh route validation. TLS has a separate six-second budget. Failed upstream connections retry after 100 ms with exponential backoff capped at one second. The existing admission deadline and revocation checks still apply.

## Verification scope

[The Verus module](../agent-operator/src/coordination.rs) checks executable demand, forwarding deadline, route identity and reconciliation decisions. Its Anvil temporal model covers one immutable Agent UID, concurrent holders, stale writes, attachment to one incarnation and eventual convergence under stable demand and fair successful reconciliation. It relates admitted slot transitions to the single-run lifecycle. It assumes serialized admission, fresh connection IDs, linearizable demand updates, accurate authentication and runtime observations, and bounded clock skew and scheduling delay within the expiry margin. The model abstracts expiry as a transition. It does not verify Kubernetes, OpenShell, TLS, the asynchronous relay or the database implementation. Administrative termination and infrastructure loss can interrupt a live connection.
