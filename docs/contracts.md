# Workload contracts

## Agent

The chart sets agent.image, agent.command, agent.binaries and agent.network. Run as UID and GID 10001. Use HOME (/sandbox/data) for durable application state. Read and search memory under /sandbox/data/memory. Submit changes through MCP. The operator supplies TASK_ID, RUN_ID, GROVE_RUNTIME_URL and MCP_AUTHORITY. OpenShell supplies the GROVE_RUNTIME_TOKEN placeholder.

### Per-agent image

Apply the updated Agent CRD and upgrade the controller before setting
`spec.image`. Kubernetes users with write access to the Agent can select a
trusted replacement for `agent.image`. Grove agent tools cannot set this field.
The replacement runs with the agent's permissions and home directory. It must
support the deployment's existing command, binary paths and network policy.
Tools and companion images stay unchanged.

Example merge patch for a single Agent

```yaml
spec:
  image: registry.example.org/grove-codex:fix-403
```

Prefer a SHA-256 digest for reproducible runs. Reusing a tag does not change
the revision. New runs use the resolved image. An active persistent run keeps
its pinned revision until the next run. To resume following the deployment
default, remove `spec.image` or set it to `null` in a merge patch.

### Runtime protocol

POST JSON to GROVE_RUNTIME_URL with Bearer authentication. Start with `{"op":"launch","run":"<RUN_ID>"}`. Retry on an explicit `{"starting":true}` response while Grove verifies Pod startup and the OpenShell main process. A successful launch claim consumes the instructions once and marks the run `Running`. If the response is lost, treat the outcome as unknown and exit without replaying the task. Store the returned agent, run, process and sandbox identifiers and send all four on subsequent operations. Use instructions, task, model, requirements, wake and persistent from the launch response.

### Runtime status

After initializing a resident, POST a complete snapshot to the authenticated runtime endpoint. Send another on each change and refresh every 60 seconds. Serialize requests and wait for each acknowledgment. A persistent launch can include `reportedServices`, the names eligible for reporting. Omission means an empty list.

```json
{"op":"status","agent":"<agent>","run":"<run>","sandbox":"<sandbox>","process":"<process>","readyServices":["app"],"activity":"Idle"}
```

Include only assigned services currently accepting connections. Remove a name from the next snapshot to withdraw it. Send an empty array when none are ready. A rejected identity, duplicate or unassigned service, or invalid activity rejects the entire update. One-shot runs do not report status.

Report `Busy` while any turn is active across all clients and threads, `Idle` when none are active and `Unknown` when activity cannot be determined. Readiness and activity are independent. The operator projects both fields and its UTC receipt time (`lastReportedAt`) into `AgentRun.status` asynchronously.

A snapshot expires 180 seconds after receipt. Expiry clears reported readiness, preserves the timestamp and sets activity to `Unknown`. A new complete snapshot restores the current state. For `Inactive`, the operator starts the idle timer on entry to `Idle`. Repeated idle snapshots preserve the deadline. A busy, unknown or expired state cancels the interval. Other sleep policies still report activity.

See the [Rust SDK](../sdk/rust/README.md) and [gateway configuration](wake-gateway.md#agent-hosted-endpoints).

### Deliveries

Human input in a launch wake or claimed delivery includes `message`, `source`, `conversation` and `body`. Treat `conversation` as an opaque key scoped to the authenticated source and this agent. The harness owns any mapping to a native session, including persistence across launches. Submit the input before sending `accept` with the message ID and, for a claimed delivery, the delivery ID. Native session IDs stay with the harness. Peer notifications carry only a message ID.

Persistent workers subscribe with op events (SSE), claim the offered ID using op claim, and acknowledge submitted input with op accept. Report op result for the same delivery with success and evidence. On-demand workers report evidence before exiting and use the process exit status. Avoid replay after an ambiguous claim. See the [controller](../agent-operator/controller/src) for the wire implementation.

#### Scheduled invocations

A persistent harness can opt in for its lifetime by sending `"schedules":true` on its authenticated `events` subscription. Grove can then assign one scheduled AgentRun at a time to the same agent and pinned revision. The harness must keep serving chat while that task executes.

1. Claim the offered ID as usual. When the response contains `invocation`, start a fresh execution context using its task, instructions, tool selection and evidence requirements. Fall back to the agent instructions when omitted. Keep the original launch identifiers, including `run`, on runtime requests. The separate `id` identifies the scheduled AgentRun.
2. Submit `result` with that ID, a boolean `success` and optional `answer` and `failure`. Skip the inbox acknowledgment. Identical results are safe to resend.
3. A claim returning `cancel: true` requests interruption of that ID only. Report the outcome when execution ends. Ignore cancellation for a task that is no longer active.

Grove can retry provisioning before claim. Losing the host after claim without a result marks the invocation Lost. A schedule has its own lifecycle and shares the agent's workspace and permissions.

#### MCP invocation context

For each scheduled MCP request, send `X-Grove-Run` with the invocation UID and optionally `X-Grove-Task` with the task name. For an explicit tool selection, send `X-Grove-Tools` as a JSON array of unqualified names for that server. An empty array selects none. Omission inherits the server catalog. Grove intersects the selection with the existing catalog for both listing and dispatch. These headers are harness-supplied context. Authorization remains bound to the agent's granted capabilities. Audit events retain the runtime identity and record the supplied `invocationUid` separately.

### Tools transport

Build every tools URL from `MCP_SCHEME` and `MCP_AUTHORITY`. For [direct MCP](direct-mcp.md), the operator supplies `https` and a run-specific supervisor Service on port 9443. Use normal TLS verification for inventory and tool calls.

Use GET /inventory and POST /mcp/GROUP at the supplied origin. Only declared executables can use the corresponding OpenShell profiles. Grove supplies `GROVE_SERVICE_PORTS` as a JSON map of required agent listeners, for example `{"app":4500,"dashboard":8080}`. The variable is absent when there are no endpoints. Bind each server to its assigned loopback port. The `app` entry also sets `GROVE_SERVICE_PORT` for the main application. Companions require that private WebSocket endpoint even when clients cannot select it. See [service routing](wake-gateway.md#agent-hosted-endpoints).

### Inference

The Helm release may supply initial settings for every agent in the deployment.

```yaml
inference:
  baseUrl: https://models.example.org/v1
  model: primary
  provider: workspace-model
  apiKeyEnv: MODEL_API_KEY
```

For an unauthenticated endpoint omit both credential fields and allow the harness executable and endpoint in `agent.network`. For authenticated inference provision the named provider in the deployment's OpenShell workspace first. Its profile must bind exactly the declared credential variable, allow the harness binaries that make requests, and enforce the endpoint host and port. Scope its rules to the required API paths. Grove attaches that provider to each agent sandbox. Tools receive their own grants. Deployments using an external tools controller must also admit this binding there.

For a trusted inference router, set `inference.allowUninspectedCredentials: true` to let model requests carry literal OpenShell placeholder syntax, including source code in conversation history. The default is false. This is a deployment-wide exception for that endpoint. It also lets stale or malformed credential references pass through. Keep request body credential rewriting disabled.

Grove requires exactly one existing REST endpoint in the agent network with the same host and port as `inference.baseUrl` and the base path followed by `/**`. For example, `http://router:8000/v1` matches `host: router`, `port: 8000`, `protocol: rest`, `path: "/v1/**"`. Grove sets `allow_uninspected_credentials` on that endpoint in the agent revision. Other endpoints, tools, binary restrictions and provider attachments are unchanged. An agent can override the model name only.

The launch response includes `inference` with `baseUrl`, `model` and `apiKeyEnv`. Unset fields are null. The entire object is null when no settings apply. The top-level `model` mirrors the resolved model. Resolution uses `spec.runtime.inference.model`, then `spec.runtime.model`, then the Helm default. The endpoint and provider are deployment settings. A model override does not grant additional network access.

The harness chooses how to use these settings and restore sessions. OpenShell supplies the credential placeholder via the named environment variable. Keep keys out of Helm values, Agent resources, launch responses and agent homes. Changing a model alias at an external router leaves the launch settings unchanged.

## Workload identity

For cross-run Agent identity and external access, see [token exchange](federation.md).

Grove provides a public verification key and a signed JWT to every workload in an AgentRun. The agent sandbox, tools sandbox, and companion pods share the public key. Each gets its own token. Shared clients such as Messenger have a separate lifecycle and receive no workload token.

Application authors can use these tokens to authenticate peers. For example, an agent harness can require a companion named `multiplayer` to present its token over a protected connection. The harness verifies the token against its own copy of the run’s public key and accepts only the subject `companion/multiplayer`. Grove leaves the handshake and access policy to the applications.

| Environment variable | Value |
| --- | --- |
| `GROVE_AGENT_ID` | Agent UID |
| `GROVE_RUN_ID` | AgentRun UID |
| `GROVE_IDENTITY_PUBLIC_KEY` | JSON public JWK for this run (OKP, Ed25519) |
| `GROVE_WORKLOAD_TOKEN` | Signed identity of this member |

The launch response includes `companions`, a sorted array of companion names. The run keeps its pinned companion set so a harness can choose its listener policy once at startup. Grove leaves authentication policy to the workload.

Verify the compact JWT against the locally provisioned key with EdDSA. Require type `grove-workload+jwt`, the matching key ID, issuer `grove`, audience `grove-workload`, version 1, and exact local `agent_uid` and `run_uid`. The subject is `agent`, `tools`, or `companion/<name>`. Check the expected subject before accepting a peer.

The operator stores the private key in its runtime database and removes the row on session cleanup. Tokens carry `iat` and have no wall-clock expiration. Each new run gets a new key. Discard the verifier when its run ends. A retained key can still verify old signatures offline.

OpenShell receives these values via `--env-from`. Companion pods receive plain environment variables. Sandbox processes and readers of workload metadata can copy and replay tokens. Use them for group identification only. The runtime API, human login, and upstream credentials use independent authentication.

## Companions

Each companion selected by the Agent's `spec.services` list from the [deployment catalog](wake-gateway.md) runs as one container in a separate pod on the default runtime. Treat attachment as authority to operate the agent. Only trusted administrators may set companion images, options or mounts. The companion authenticates its own users.

Grove isolates companion egress with a namespace policy and a separate grant to the assigned supervisor TCP listener. Its hostname resolves through the pod host aliases. No DNS or general outbound access is required. For a companion with `kubernetesApi: true` also configure `companions.kubernetesApiEndpoints` with the exact API service and backend addresses seen by your CNI. An example configuration follows.

```yaml
companions:
  kubernetesApiEndpoints:
    - {ip: 10.96.0.1, port: 443}
    - {ip: 192.0.2.10, port: 6443}
```

The default endpoint list is empty. Keep it current when the API moves. Additional NetworkPolicies can grant access for specific companions. Policies are additive and enforcement depends on the CNI, including how it handles service translation and traffic to the local node. The operator reconciles the listener grant before starting the pod. Shared clients keep their own network policies.

The companion connects to `GROVE_ENDPOINT` over WSS using `GROVE_CA` as its PEM trust bundle. Preserve the hostname for TLS and HTTP. The pod's host aliases map that name to its dedicated supervisor. The operator supplies `GROVE_AGENT` (UID), `GROVE_OPTIONS` (JSON), and optional read-only directories `GROVE_STORE` and `GROVE_CONFIG`. Only `kubernetesApi: true` projects a ServiceAccount token. The companion installer supplies that ServiceAccount and its RBAC.

Use dedicated OpenShell supervisors in the operator namespace with the standard supervisor ingress isolation enabled. Restrict Pod and NetworkPolicy writes to trusted administrators. The CNI must enforce NetworkPolicy and no additional rule may grant broad access to the listener. The grant covers the supervisor's application port, so expose only the intended service. Grove selects the source by run UID, companion name and sandbox/process identity, and selects the destination by dedicated sandbox ID. The operator waits for removal of the companion pod, Service and policy before normal sandbox retirement. An unexpected process restart in the same sandbox can precede reconciliation. NetworkPolicy alone cannot authenticate a process or forcibly close an existing stream.

For bundled OpenShell, enable gateway mTLS and the supervisor HTTPS listener. Use the same domain for companions and the listener.

```yaml
companions:
  domain: apps.grove.internal
openshell:
  gatewayConfig:
    openshell.gateway.mtls_auth:
      enabled: true
    openshell.gateway:
      enable_gateway_service_routing: false
    openshell.supervisor.app_listener:
      enabled: true
      port: 9443
      base_url: https://apps.grove.internal
    openshell.drivers.kubernetes.sandbox_runtime.app_listener:
      tls_secret_name: grove-application-tls
```

Helm generates the wildcard server certificate and preserves it across upgrades. For external certificates set `companions.useExistingTLS: true` and supply the `grove-application-tls` Secret with tls.crt and tls.key plus a `grove-application-ca` ConfigMap containing ca.crt. Restart supervisors after TLS rotation. Enabling the listener requires recreating existing dedicated sandboxes.

### Shared clients

For an existing in-cluster client, set `companions.domain` and map each enrolled Agent name to one or more pod label selectors in the same namespace.

```yaml
companions:
  domain: apps.grove.internal
  sharedClients:
    researcher:
      - {app: shared-client}
```

While the run is live, Grove creates a ClusterIP Service and ingress NetworkPolicy named `grove-app-<agent-uid>`. The client owns its deployment. Read the Service's `app` port and `workloads.grove/application-host` annotation. Verify the AgentRun owner and supervisor selector against current enrollment before each reconnect. Dial the Service using the application host for SNI and HTTP Host, and trust the public `grove-application-ca` ConfigMap. OpenShell terminates TLS. The harness and client own any additional application authentication.

## Tools

Supply tools.image, tools.command and tools.binary. The standard Rust server listens on loopback port 8787 in its own sandbox. It checks operator permissions and invocation selection for both discovery and calls. Its operator credential is separate from the runtime credential. The writable memory mount and private /history Git directory belong to tools. An unfinished commit blocks archival retirement.

The operator recognizes core capabilities without configuration. Deployments supply all named profiles. Add deployment-specific grants through Helm values. For example, the following catalog allows a reviewer to read a project and send a message.

```yaml
operator:
  capabilities:
    project.read: {delegable: true}
    project.edit: {}
    project.release: {requiresEnrollment: true}
  profiles:
    reviewer: [project.read, message.send]
    editor: [project.read, project.edit]
```

Capabilities default to nondelegable. Only a caller with delegation authority can pass a delegable capability it holds. Set `requiresEnrollment` for grants that require an operator-managed Agent binding. The operator.profiles map contains literal grants. Use [AgentProfile resources](agent-profiles.md) for nested profiles, prohibitions and environment hints. An Agent can combine profiles and literal grants. Revocations take precedence.

The catalog controls authorization. To expose a tool, bind its extension to the corresponding capability and configure its providers separately. Review persistent workloads and existing grants before changing profile definitions.

An extension image includes a fixed executable under /opt/grove/. In tools.extensions, map a lowercase group to capability, executable, providers and tools. Each tool declares name, description and inputSchema. Include OpenShell provider profiles in tools.providers and provision their credentials separately. Declare a custom capability in the operator catalog or use a built-in capability. The server writes a JSON object containing name and arguments to stdin and reads one JSON result from stdout. Extensions share the tools sandbox trust boundary.

Verus covers the tool admission and document policy predicates. The Rust MCP transport and executable adapters are outside that proof.

## Tools storage

Grove requests `workspace_volume: empty_dir` for both the framework and additional
tools sandboxes. OpenShell uses a pod-local workspace when it needs to supply
one. An explicit data mount can suppress the automatic workspace entirely.
Only explicitly mounted storage persists across pod replacement. Grove keeps
private memory and history on the same claim as the agent home. Each
container receives only its designated subdirectories. See [mounts and access](repository-routing.md).

## Tool history

The Grove tools dispatcher logs authenticated `tools/call` requests, including
denials, on the tools server's private `/audit` mount. Each JSON line carries
a UTC timestamp, agent UID, run UID, server identity and call ID. A start
contains the server, tool name and arguments. The matching completion records
the outcome and elapsed microseconds. Missing completion means the outcome
is unknown. A missing record does not prove a call never ran.

The dispatcher masks common credential and free-text fields recursively before
writing. It also masks URLs, strings longer than 256 bytes and strings containing
characters outside ASCII letters, digits and `._:/-`. Argument payloads over
16 KiB are replaced with a byte count. Short identifiers, numbers and field names
can still contain sensitive data. Restrict access to the log and its destination.
The log excludes response bodies, shell commands outside MCP and model
transcripts. Tools and their extensions are trusted writers. The agent container
has no audit mount.

Each peer stores up to 64 MiB of audit file contents and 4,096 files per agent.
The limits include quarantined files and apply with or without a sink. Filesystem
metadata and block allocation take additional space. When a record does not fit,
the dispatcher keeps existing records and continues tool execution. A successful
delivery frees space. For local-only retention, archive and remove closed files
while the peer is stopped. On startup the peer accounts for retained files on
its own mount.

A successful start write waits for a local flush before dispatch. A successful
completion write waits for a local flush before returning. Up to 32 concurrent
records share a flush without a batching timer. A sequential call still incurs
two data flushes. Remote delivery runs independently.

### Audit delivery

By default Grove records tool calls locally. Set `tools.audit.enabled: false`
to disable recording, the private audit mount and the audit provider grant.
Leave `sink` null for local retention. Set `tools.additionalServer.audit: true`
to include a second Grove tools server. Custom servers implement their own logging.
For deployments supplying `pairs.json`, put the same `audit` object at its root.

The built-in S3 sender runs in the tools process. Example Helm values for an
existing provider follow.

```yaml
tools:
  audit:
    enabled: true
    sink:
      type: s3
      provider: audit-s3
      endpoint: https://s3.example.org
      bucket: grove-audit
```

Declare the provider under `tools.providers`. Configure OpenShell for S3
SigV4 signing on the endpoint, restricted to PUT on
`/grove-audit/events/**` from the tools binary. OpenShell can match ancestor
executables, so treat child adapters as trusted writers too. Keep credentials
in OpenShell. The sender uses the supervisor CA and requests
`bucket-owner-full-control` on each object.

The sender writes newline-delimited JSON at
`events/<agent UID>/<UTC date>/<run UID>/<peer>/<batch UUID>.jsonl`.
Only HTTP 200 retires a batch. A failed PUT or 15-second timeout leaves
the batch queued for retry with exponential backoff. Restarts reuse the
same key and payload. The publisher quarantines malformed filenames,
oversized batches and files containing invalid records under unique
`.invalid` names on the same mount. Valid records can still be delivered.
Quarantined files count toward the local quota until an administrator
archives and removes them with the peer stopped.

Logging and delivery failures allow tool execution to continue. Local write
failures can lose records. Short-lived servers can leave pending batches
until the next launch. Deleting the home removes unsent data.

### Audit metrics

The existing live tools collector exports these Prometheus series with the
registered agent label, mode and peer (`core` or `site`). The tools statistics
endpoint reads in-memory counters. Inactive peers disappear from gauges, and
brief runs can finish between samples.

| Metric | Meaning |
| --- | --- |
| `agent_audit_spool_bytes` | Retained bytes, including invalid files |
| `agent_audit_spool_files` | Active, sealed and invalid files |
| `agent_audit_invalid_files` | Files retained for inspection |
| `agent_audit_dropped_events_total` | Event writes that could not be confirmed, including quota failures |
| `agent_audit_publish_failures_total` | Publisher setup or delivery attempts that failed |
| `agent_audit_delivered_batches_total` | Batches acknowledged and retired locally |
| `agent_audit_flushes_total` | Successful local data flushes |

## Additional MCP server

The operator can launch one additional OpenShell sandbox per run. The harness connects directly to both servers. Example Helm values for a capability defined in the deployment catalog follow.

```yaml
tools:
  additionalServer:
    name: notes
    capability: notes.read
    image: registry.example.org/notes:v1
    command: [/app/server]
    providers: [notes-api]
```

Declare each provider under `tools.providers` and provision it in OpenShell. Scope it to the intended executable and upstream endpoint. The operator starts this server only for agents with the bound capability. The framework server retains operator access, private memory and local Git history. The additional server receives its configured providers, a separate workload identity and no private memory or history mounts.

Listen on loopback port 8787 and accept MCP HTTP POST at `/mcp`. OpenShell exposes HTTPS on port 9443. The harness receives `GROVE_MCP_SERVERS`, a JSON object keyed by server name. Each entry has either a `url` for MCP or an `inventory` URL returning `{"servers":["group"]}` for endpoints at `/mcp/<group>`. The `grove` entry uses inventory. Keep group names unique and reserve `agents` and `memory` for Grove. The manifest contains no credentials.

The server must enforce `GROVE_TOOL_SELECTION` at discovery and dispatch. Its value is JSON null for unrestricted selection or a list of allowed `group.tool` names. An empty list allows nothing. OpenShell scopes network access and credentials. It cannot enforce individual MCP methods on behalf of an arbitrary server.

When supplying `tools.configuration`, define `additionalServer` and the corresponding `toolBindings` in `pairs.json`. A site using `toolProfiles` sets `inventory: true` on the additional server and uses profile groups to assign integration credentials.

## Site integration

For a custom harness, supply the complete non-secret framework files as a string map under `tools.configuration`. Grove mounts the resulting ConfigMap in the operator and rolls it when the content changes. The workspace and direct MCP domain in `pairs.json` must match the release. Use `operator.extraIngress` to grant Prometheus ingress on TCP 9098.

The optional `grove-tools --adapter` entrypoint loads one image-owned executable at /opt/grove/adapter. It has the same trust boundary as the tools host. The host reads newline-delimited JSON from its child. First send a groups object mapping each enabled group to its tool schemas. The host intersects those declarations with MCP_TOOLS, built-in privileged action checks and the per-run selection. It checks again at dispatch. Each request contains id, group, name and arguments. Respond with the same id and a result value. Reserve stdout for this protocol. A failed exchange closes the stream to avoid assigning an ambiguous reply to another request.

Grove reserves `agents` and `memory`. When `agents` is enabled the host fetches
permissions from the controller and serves agent tools directly. The adapter
receives the selected tool names as JSON in `GROVE_TOOL_SELECTION` (null for
unrestricted selection), without the operator URL or token. The host filters memory by the run's tool list,
initializes the private store, applies seeds, and owns local history and recovery. The adapter receives the remaining groups in `MCP_TOOLS` and
validates its own calls. The host strips `ARCHIVE_AUTH`, `MEMORY_REMOTE`, and `GROVE_AUDIT_SINK` from
adapter and extension environments. This keeps the API separate. Processes in
one tools sandbox share the same trust boundary.

Supply a custom tool's repository as a separate URL in the deployment's tool
environment. Scope a distinct OpenShell provider to its repository and executable.
The tool can use `TASK_ID` and `RUN_ID` as context. Neither identifies a private
archive server. Keep credentials in OpenShell and URLs free of passwords.

Allow the host executable on the operator provider for seed delivery.
The host accepts `history`, `status`, `diff REVISION` and `restore REVISION`
as administrative commands outside MCP. Each restore creates a local commit
on top of the current history. Tools recover interrupted edits at startup.

## Deployment settings

Install Grove and the bundled OpenShell gateway in one Helm release. The operator
uses the infrastructure client certificate to create its workspace and initialize
provider profiles. OpenShell can start independently of the Grove issuer.
For application ports, enable `allowWorkspaceAccess`, configure gateway mTLS,
and use an HTTPS supervisor application listener or authenticated gateway
routing. Keep unauthenticated users disabled. Grove checks the gateway
configuration before exposing application ports.

For an external OpenShell gateway, configure `gatewayService`, `gatewayPodPort`, `gatewayConfigMap` and `gatewayClientSecret`. Set `gateway` to the HTTPS service URL if the service and pod ports differ. The operator supplies both the pod forwarding destination and the public authority to the CLI. The bundled gateway uses its chart's service name and port. With custom cluster DNS, also set `openshell.server.grpcEndpoint` to `https://SERVICE.NAMESPACE.svc:PORT` using the service port and the short DNS name in the gateway certificate.

External Gitea supports `gitea.scheme: https`. Set the host and port separately and ensure the shared mirror controller trusts the server certificate. Bundled Gitea uses HTTP.

Grove uses the fixed API group `agents.grove`. Runtime and workload metadata use `runtime.grove` and `workloads.grove`. The multiplayer companion owns `codex-proxy.grove`.

Set `operator.sandboxConcurrency` to an integer from 1 through 64. The default is 4. The operator bounds concurrent sandbox mutations across launch, replacement and cleanup. Each process separately uses this setting for concurrent inventory reads and reconciliation work. It does not impose a cluster-wide request limit.

The operator checks the active run and pinned AgentRevision before granting access to each tools sandbox. Inconsistent bindings block admission.

The operator reads three data files from the grove-runtime ConfigMap. They are `pairs.json`, `agent-operator.yaml` and `grove-runtime.yaml`. The `agent-controller tool-plan` command accepts a JSON object with `row` and `settings` on stdin and emits the owner, expected grants, policy, mounts and version. Only the operator resolves public launch variables from `GROVE_TOOLS_ENV_<NAME>`. Use OpenShell providers for credentials.

The `bindings` map in pairs.json pins each enrolled workload to a claim, PVC UID (`pvc`) and profile. The optional `historyConfigMaps` map selects pre-existing targets by workload name. Grant the operator get and patch access to those specific ConfigMaps. Run status is published independently of this projection. The chart exposes these maps as `operator.bindings` and `operator.historyConfigMaps`.

## Agent identity and replacement

Configure shared clients and home bindings by Agent name. The operator records the first UID for each reserved name in SQLite. Preserve this database across upgrades. A new Agent with the same name and a different UID cannot take over that binding. The cluster administrator controls initial enrollment.

For an intentional replacement, drain active and queued runs, stop reconciliation and back up the database and storage. Stage replacement objects without starting workloads. Verify both Kubernetes UIDs and the retained home volume. Provide a JSON array of mappings, for example:

```json
[{"name":"researcher","from":"18bd4184-7517-4b8d-b7b1-34914661707c","to":"8afdf983-b5d4-4338-baf4-74e37c043359"}]
```

```sh
agent-controller transfer /backup/agent.db /staging/agent.db < transfers.json
```

The command reads a consistent source snapshot and requires a new destination path. It updates identity references in the copy, retains the original storage key and records each transfer. Historical commit contents and message text remain intact. For databases without prior pins the administrator must validate the source mapping against a trusted inventory.

Review and update Kubernetes references, including owners, schedules and volume metadata, separately. Never replay historical runs. Activate the new database only with the matching resources and retain the original snapshot and inventory together for rollback.
