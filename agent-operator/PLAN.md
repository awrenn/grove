# Agent operator design

## Boundary

One Rust operator reconciles three namespaced resources and serves authenticated requests from enrolled users and per-run runtime and tools sandboxes. A single active process owns SQLite on a PVC for messages, audit, execution receipts and durable handoff decisions. Kubernetes owns the desired objects. Agent homes and private memory survive runs. Use OpenShell for credentials. Keep infrastructure and configuration in Git. No extra queue, credential proxy or policy service.

Build the model before the adapters. Use [Anvil](https://github.com/anvil-verifier/anvil) and its [temporal logic library](https://github.com/anvil-verifier/verus-tla) for state transitions and proofs in Verus. Keep network, storage and time behind explicit contracts. Model cluster interleavings and prove convergence under stated fairness and availability assumptions before claiming controller liveness.

## Resources and authority

* **Agent** holds durable identity, instructions, home, memory and capability definition. Use immutable UIDs across references, never a reused name. Rust defines capabilities, their intrinsic delegability and profiles. Resolve profile names and literal grants by union, then subtract revocations. Reject unknowns. Every invocation gets the target's full current authority. Check current authority on every API operation.
* **AgentRun** invokes one agent. **AgentSchedule** creates runs on a recurring schedule. Both accept an existing agent or an inline definition with literal capabilities. Materialize inline agents once with generated names, persist the UID and reuse it on retries and future ticks. Keep one-shot memory for forensics. Seed a new home once from empty state, supplied content or selected/all documents from published memory authorized by current ownership. This is an independent copy. Parents receive explicit results only. Read and clone grants are independently delegable within the current subtree.
* Delegate(n) allows creating children with only transferable permissions held by the parent. Delegate(m) requires 0 < m < n. Use the greatest granted depth after composition. Bound breadth separately. Apply admission checks to invocation of existing agents too, to prevent indirect privilege grants. Persist the authorizing identity and original run ancestry. Reparenting never resets depth.
* Shepherd is the unique undeletable root. Maintain an acyclic ownership tree. Transfer surviving children and owned schedules to the nearest surviving ancestor on deletion. Preserve creator history. Avoid cascading Kubernetes owner references for these resources. Disable schedules with deleted targets, never retarget by name.
* ManageAgents and ScheduleAgents govern owned resources. ManageAllAgents and ManageAllSchedules govern administration. These are nondelegable. No self-editing. Validate new grants as for creation. Shepherd can revoke and restore rights and alone can cancel runs. Schedule authorization is checked on creation and edit. ScheduleSelf is nondelegable and permits a recurring invocation with identical creator, owner and target UIDs. Self-schedules require this grant at each tick. Delegated schedules resolve the current target definition independently of the creator. Review how to prevent old task text gaining authority after target changes before enabling live invocation.

## Execution

Serialize per agent initially as scheduling policy. Suspension blocks new launches while current runs continue. Each launch provisions an OpenShell agent sandbox with its Codex app-server and a distinct paired tools sandbox with provider grants. Bind operator credentials to agent UID, run UID, audience and expiry. Authenticate before dispatch, reject stale sessions and renew for long runs. Keep database and Kubernetes access outside both sandboxes.

Retry transient infrastructure failures with backoff before handoff and during cleanup. Keep the run in Provisioning until the authenticated harness claims the handoff with a started Pod and ready OpenShell process. Commit the claim and transition to Running together before releasing instructions. An ambiguous handoff must be investigated or failed without automatic replay. A crash here can cost an invocation. Model failures are final. Parents can initiate a fresh run. Schedules continue. No mandatory runtime deadline. Shepherd monitors telemetry and can stop an individual run. Persist evidence, archive memory and release resources on exit. Do not infer external delivery from run success.

The [queue rule](src/queue.rs) proves the per-step waiting bound, head-only promotion and rejection without growth. The trusted adapter serializes decisions against SQLite and removes the promoted reservation in the admission transaction. Decreasing a limit preserves previously queued work. The bound covers admitted reservations. Kubernetes can contain additional objects pending reconciliation or carrying terminal rejections.

The [run lifecycle](src/lifecycle.rs) separates loss of a workload from the outcome of its individual actions. Two observations of an absent Sandbox and pod at least 60 seconds apart allow cleanup and terminal Lost. Discovery and the clock are trusted inputs. Cleanup still requires successful infrastructure operations. An unresolved inbox delivery retains its own evidence state.

### Grove storage decision

Give each agent a private filesystem PVC using ReadWriteOnce. Schedule its
OpenShell agent and tools sandboxes on the same node for the lifetime of the
pair. Respect the volume's topology and bind placement to the current pair,
without pinning unrelated agents to that node. Keep distinct identities.

| Path | Agent | Paired tools |
| --- | --- | --- |
| `/sandbox/data/memory` | Read-only CLI access for reading and searching | Commit locally and mirror to Gitea asynchronously |
| `/sandbox/data/knowledge` | Read, search and edit the working tree locally | Sync and publish selected files to Gitea when authorized |

Mount only the authorized subdirectories in tools. Preserve automatic prompt
context and the local working tree. Test CLI reads, rejected direct memory
writes, visibility of tool edits, knowledge publication and independent
placement of two pairs before claiming multi-node support.

### Wake transport

Use the existing operator and SQLite for durable delivery. The runtime
initiates an authenticated connection through OpenShell with a run-specific
identity separate from the tools grants. Keep the protocol harness-neutral.
The shared agent home carries no operator traffic.

1. Expose launch input and any initial wake to the admitted runtime. Stream
   subsequent delivery notifications to persistent runtimes. On reconnect,
   recover outstanding work from SQLite. A notification only signals availability.
2. Atomically claim an invocation before submitting it. Bind the claim to the
   agent, run, invocation, sandbox and process. A repeated notification never
   authorizes another submission.
3. Record acceptance after the harness accepts the input. Preserve human
   conversation continuity. An inbox notification leaves peer messages unread
   until the agent reads them.
4. Persist result receipts idempotently under the original binding. Apply
   the status model below. A transport retry may repeat a receipt, never a turn.

The [Verus model](src/identity.rs) checks the claim and acknowledgement transitions. Test operator
restart, disconnect before and after claim, duplicate notifications, lost
acknowledgements, stale identities and late receipts. Exercise both sleeping
and active agents without an operator workspace PVC mounted in either sandbox.

### Tools sandbox ownership

The [pair model](src/pair.rs) decides whether to wait, provision, keep, delete or reject a companion. An admitted operator run can provision a missing companion as soon as the gateway assigns its physical sandbox ID and confirms the expected policy. Other owners wait for Ready. The operator rechecks the binding after admission and pins the physical ID before issuing the tools create. The eventual process must match the pinned sandbox.

For a fixed pair, the model proves the agent and tools readiness signals commute, duplicates are idempotent, and retirement wins over either signal. The Keep decision requires matching identities, the current profile and both Ready signals. The proof assumes accurate observations. It does not verify the forwarding process or atomicity of external gateway requests.

A retired owner or a changed profile requires removal of the matching companion. Immediately before removal, confirm the physical IDs of both the owner label and the companion. The adapter supplies authenticated observations and verifies workspace, storage, policy and run admission.

### Runtime and invocation observations

[The status model](src/status.rs) covers a single admitted invocation once its sandbox and main process instance are known. The harness is the detached sandbox entrypoint and receives its execution inputs at launch. A replacement operator reads OpenShell state and durable evidence. It needs no live session with the harness. The [controller adapter](controller/src/runtime.rs) applies these decisions during reconciliation.

| Observation | OnDemand | Persistent |
|---|---|---|
| Runtime ready or inventory temporarily unavailable | Preserve last known progress | Preserve last known progress |
| Bound process exited | Zero succeeds, nonzero fails | Unresolved work becomes unknown |
| Bound process confirmed lost | Unresolved work becomes unknown | Unresolved work becomes unknown |
| Valid final invocation receipt | Diagnostic evidence | Resolve the invocation even after process replacement |

Bind each observation to the original sandbox and main process instance. A replacement process has a distinct identity. The adapter must report confirmed replacement as loss of the original instance. Ignore observations from unrelated instances. The first final outcome stands. Unknown never authorizes a replay. Cancellation authorization and pre-launch retries belong to the run lifecycle.

An on-demand harness must check all required evidence and durably publish its result before exiting zero. A persistent harness must commit one final receipt per invocation keyed by agent UID, invocation UID, sandbox ID and main process instance ID. Keep receipts across process replacement. Validate their provenance before applying them. A missing receipt leaves the outcome unresolved. The proof assumes valid observations and does not establish receipt authenticity or external delivery.

Prometheus can report activity and latency independently. A ready sandbox may be idle. A stale scrape says nothing about completion. Metrics, tool calls and observer availability never decide an invocation outcome.

## Grove user identity

Grove owns application users, permissions, device certificates, enrollment
requests and an append-only audit history in the operator's SQLite database.
Kubernetes provides connectivity. Each device generates its private key locally
and sends a signing request to the operator through the Grove CLI.

### First administrator

Bootstrap once per Grove database. For an existing installation, Helm can
name an enrolled user to promote. Require an exact match and fail bootstrap
if the user is missing. For a fresh installation, Helm provisions a single-use
enrollment secret. Redeeming it approves the first user and device.

Assign the administrator role to the user. It grants every current and future
Grove permission across all agents. Device validity and revocation checks still
apply. Record the grant, the consumed bootstrap state and the audit event in
one transaction. Helm upgrades must preserve subsequent role changes.

### Enrollment and access

After bootstrap, an administrator approves each new account and its first device.
An authenticated user can approve additional devices for their own account,
renew certificates and revoke devices. Bind approval to the specific request
and public key. Record each decision and certificate action in the same
transaction as the state change, including time, actor, acting device when
known, target and outcome.

Preserve the issuing CA, human identifiers, certificate fingerprints,
issuance times and revocations. Do not infer
administrator status from enrollment order.

For live access, the CLI presents its device certificate to the operator.
Check user status, device validity, revocation and permissions before issuing
a short-lived token for OpenShell. Keep chat traffic off the operator.

## Messaging and discovery

Store immutable two-party messages with authenticated source, destination, thread, reply link, subject, body, timestamp and remaining hops. Separate read receipts include the reading run. Agents can see only sent and received history across their runs. Provide self and run inspection, FIFO unread metadata, thread summaries with unread counts, paginated filtered history, search, read, send and reply. Reading acknowledges only returned incoming messages, atomically at the operator. A lost response can leave an acknowledged message recoverable through history.

Notify an active runtime or wake a dormant agent. Coalesce pending messages. Retry infrastructure until launch. Keep unread messages through suspension. Enforce wake rate limits and decreasing causal hop budgets including new threads from message-triggered work. Carry causal state across retries. MessageSend permits any known peer, independent of discovery.

Directory entries are optional Markdown in a shared memory store, bound to verified identity. Everyone may browse and search. DirectoryPublish permits editing one's own entry. DirectoryHistory grants access to the change log. Mark suspended agents unavailable and remove deleted entries. A monitor reports abuse to Shepherd via ordinary messaging. Only Shepherd enforces moderation and revocation.

## Integration sequence

1. Check executable delegation and lifecycle decisions against the formal model. Exercise crash windows and private inbox behavior locally.
2. Bind UIDs to CRDs and authenticated operator requests. Model resource versions, duplicate events, cancellation, suspension, schedules and ownership transfers. Test restart recovery between SQLite commits and Kubernetes updates. Use stable operation keys and reconcile observed state.
3. Connect the existing OpenShell launcher, archive, telemetry and MCP tools. Verify cross-agent denial, revocation, recovery and cleanup with the framework. Keep durable run records independent of sandbox lifetimes.
