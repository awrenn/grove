# Grove operator

[Design](PLAN.md) · [Controller](controller/src/main.rs) · [Install](../README.md) · [CRDs](deploy/crds.yaml)

The operator runs in the OpenShell namespace. One Rust process reconciles agents, schedules and runs, serves the internal tools API on port 8080 and exposes Prometheus metrics on port 9098. SQLite lives on its own PVC. Use one replica with Recreate. It needs the existing OpenShell workspace, dedicated supervisors, runtime and archive enrollment.

The controller waits for initial lists of Agents, AgentRuns and AgentSchedules. Grant its Role namespaced get, list and watch access to all three resources. Enabling the [wake gateway](../docs/wake-gateway.md) adds a shared WakeDemand watch and initial list. The [watch loop](controller/src/watch.rs) coalesces changes by UID. An inbox message, runtime receipt or demand transition queues its agent. A run change queues its owners and their unfinished runs. An agent definition change also queues schedules targeting it. Deletion uses ownership indexes to find children and schedules to reparent. When a run arrives ahead of its agent, the controller looks up the name from the watch, a successful create, or a stored UID binding. A direct Kubernetes read must match the UID. If an external run names a UID the controller has never seen, its status stays `Pending` with reason `AwaitingAgent` until the agent watch delivers that UID or the lookup deadline expires. The deadline is measured from the run’s Kubernetes creation time and defaults to 60 seconds (Helm `operator.agentLookupTimeoutSeconds`, environment `GROVE_AGENT_LOOKUP_TIMEOUT_SECONDS`). At expiry a healthy watch with no matching UID yields terminal `Rejected` with reason `AgentNotFound`. After a watch error the controller waits for a fresh snapshot before rejecting overdue runs. This deadline only covers unresolved targets before admission. A known name that has been deleted or reused cannot authorize the run.

The [dispatcher](controller/src/watch/dispatch.rs) defaults to eight concurrent agent UIDs per operator. The operator runs on one node. Multiple releases on the same node have independent limits. Configure `operator.reconcileConcurrency` in Helm or `GROVE_RECONCILE_CONCURRENCY` directly (1–64). This limit is independent of sandbox creation concurrency. Each pass processes the agent, its targeted schedules and selected runs in order. Changes during a pass coalesce by resource UID and wait for the affected pass to finish. The next free slot takes queued work immediately. A slow request consumes one slot, and if every slot is waiting on I/O, reconciliation waits for a slot to free up.

The [indexes](controller/src/watch/keys.rs) and deadline queue are in memory. Watches resume from the last resource version. Startup and overflow of the internal agent notification channels trigger a full pass. After a watch expires, the controller compares the replacement list with the previous inventory by UID. It queues changes, deletions and their affected owners or targets. A recovered agent watch also rechecks missing-agent deadlines deferred during the outage. Unchanged objects retain their timers and run workers. Fetching and comparing the list still costs time and memory proportional to the watched inventory. Cron deadlines, mailbox cooldowns, worker deadlines and retries enqueue individual keys. A cron deadline wakes the controller to check the current local minute and persisted last tick. Inbox runs can start in the pass that creates them, subject to per-agent concurrency checks.

Tool calls use the watch index to resolve agent and schedule UIDs to Kubernetes names. The operator reads the caller and any named target directly and checks their UIDs. It rechecks the session after those reads. A missing route fails the request without a fleet scan.

Owner listings perform one live read per indexed child or schedule to verify its UID and current ownership. Successful creates are visible while watch delivery is pending. Ownership transfers can take until the next watch event to appear for the new owner. Explicit fleet-wide administrator listings read pages of 100 and return the combined result. Directory search still reads the published advertisements.

The [SQLite guard](controller/src/database.rs) is local to a thread. The compiler rejects holding it across an await in spawned tasks and the main reconciliation loop. Synchronous filesystem access still needs review. Tool requests release SQLite before calling Kubernetes, reading archives or waiting on directory writes. Calls that return external data recheck the session before returning it. Conflicting mutations still serialize by agent or revision UID, so a delayed write can delay another change to the same agent.

Git directory reads use immutable snapshots on blocking workers. A single writer orders commits to the shared branch and checks the expected document revision when each write executes. It accepts up to 128 pending changes and rejects excess submissions. Account revocations use a separate publisher that batches up to 32 requests, snapshots SQLite and releases it before updating the ConfigMap. Failed updates retry with backoff and a fresh snapshot.

Each parent run can have three active children. The [admission check](src/queue.rs) counts watched children and pending creates under a single operator. A rejected create releases its reservation. If the API response leaves the outcome uncertain, the reservation counts until the watch resolves it or the parent finishes. A full parent can check up to three accepted creates by name to recover missed completions. Verus checks the bound on the modeled transitions. The [controller tests](controller/src/tests/scoped.rs) exercise watch delivery and concurrent requests against a simulated Kubernetes API.

The operator watches Sandbox and Pod metadata with namespaced get, list and watch permissions. OpenShell's status-only WatchSandbox stream uses the gateway client certificate and reports main-process changes independently of Pod updates. A workload watch reset rechecks outstanding runs. The operator checks current workload identity before acting on a notification. Timers cover scheduled work, lease renewal, startup deadlines, loss confirmation and retries.

For standalone WebSocket traffic, see [wake gateway setup and proof assumptions](../docs/wake-gateway.md). The [coordination module](src/coordination.rs) models the operator and gateway together using Anvil temporal logic.

## Tools sandbox lifecycle

The [operator](controller/src/runtime/pairs.rs) watches OpenShell Sandbox metadata in its workspace. It fetches changed objects from the gateway by name and confirms their physical IDs. For operator runs the tools sandbox can start while its owner initializes. This requires an assigned physical ID, active run, matching home, empty agent provider list and verified network policy. The operator pins the owner ID before creating tools. Both sandboxes must be Ready and pass live policy checks before admission. The active run’s AgentRevision determines the tools plan. The operator removes tools during cleanup before revoking the run provider.

The [gate](controller/src/runtime/pairs/gate.rs) coordinates launch and cleanup for each workload. The operator verifies the active owner and pinned revision before granting ingress to the paired supervisor.

The operator handles archive enrollment, directory mirrors and Prometheus collection. Live MCP calls travel directly between OpenShell supervisors. See [direct MCP](../docs/direct-mcp.md).

## Local checks

The ignored Linux test `watch::recovery::live_run_watch_recovery` measures AgentRun watch expiry against a quiet test namespace. Set `GROVE_BENCH_CONTEXT`, `GROVE_BENCH_NAMESPACE`, `GROVE_BENCH_API` (expected server URL without trailing slash). Use a fixture with a single root, persistent running workers, no schedules and all completed runs archived. Run `cargo test --locked --manifest-path controller/Cargo.toml live_run_watch_recovery -- --ignored --nocapture` in a dedicated process.

The client requests cursor 1 for its first watch and requires a real HTTP watch event with code 410. It uses the normal reflector and measures the replacement response, local index, full reconciliation pass and watch resumption. Writes go to the test API and SQLite fixture. The test uses its local catalog and simulates occupied worker slots. It resets its own Linux RSS high-water mark after warm-up. Results describe the client process and exclude real worker execution and live status writes.

Run `cargo test --locked --manifest-path controller/Cargo.toml demand_relist_cost -- --ignored --nocapture` to measure local JSON decoding and cache replacement with ten active holders and one missed deletion. This excludes network transfer and agent reconciliation.

Run `cargo test --locked --manifest-path controller/Cargo.toml idle_fleet_cost -- --ignored --nocapture` to time index construction from synthetic lists and 1,000 incremental updates at each fleet size. Each update toggles one agent with one bound schedule. The benchmark includes local SQLite and mock Kubernetes writes. It excludes network latency, sandbox launches and the full reconciliation pass after a relist.

See the [operator API inventory and generated scenarios](../docs/operator-api.md) for coverage, replay commands and open specification questions.

Run from this directory. These checks use an in-memory Kubernetes API, temporary databases and synthetic events. They do not launch agents or require cluster credentials.

```sh
cargo run --locked --example lifecycle
cargo test --locked
cargo test --locked --manifest-path controller/Cargo.toml
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --manifest-path controller/Cargo.toml -- -D warnings
./verify.sh
```

The proof script targets Linux x86-64. It needs rustup, a C compiler, curl, unzip and sha256sum. It installs Rust 1.100.0 under target and checks the downloaded Verus and Z3 archives. [Anvil's temporal logic crate](https://github.com/anvil-verifier/verus-tla) pins vstd. Ordinary Rust builds erase proofs.

Regenerate the schemas from the Rust types after changing them.

```sh
cargo run --locked --manifest-path controller/Cargo.toml -- crds > deploy/crds.yaml
```

## Resources

The API group is agents.grove/v1alpha1. The resources are namespaced. See [Agent revisions](../docs/agent-revisions.md) for execution history and the upgrade procedure. A name is for display and lookup. References use Kubernetes UIDs. An Agent has a durable home and an independent archive. Its identity survives changes to its owner. The Shepherd UID is pinned in SQLite. Deleting an agent transfers owned schedules and children to its nearest surviving ancestor. The agent home and archive are retained. Suspension blocks future launches and leaves running invocations alone.

### Model selection

Set Helm `inference.baseUrl` and `inference.model` for the deployment.
An Agent can pin `spec.runtime.inference.model`. It takes precedence over
`spec.runtime.model` and the deployment default. The operator delivers the
resolved setting through the [launch API](../docs/contracts.md#inference).
The next run resolves changes to the effective configuration. Persistent and one-shot runs keep their pinned launch configuration.

### Agent isolation

Set `spec.secure: true` to request the RuntimeClass named by the release's `isolation.secureRuntimeClass`. The agent and tools each run in a separate OpenShell sandbox. [Companion pods](../docs/contracts.md#companions) use the cluster default, as do the operator and shared services.

Set `spec.secure: false` to use the cluster default. Omitted values, including inline and delegated agents, inherit `isolation.defaultSecure` (false by default). All invocation sources follow the same rule. RuntimeClass edits apply on the next run.

Helm rejects a secure default without a class name. An explicit secure request with no class marks the agent Invalid and rejects new runs. The cluster administrator installs the runtime, registers the RuntimeClass and admits it in OpenShell. If that class is unavailable, provisioning cannot switch to another runtime.

### Runtime policy

Set the policy on the Agent independently of its capabilities and invocation sources.

```yaml
spec:
  runtime:
    mode: Persistent
```

- `OnDemand` is the default for operator-managed agents. A message can wake the agent. Each invocation releases its OpenShell sandbox and paired tools after completion.
- `Persistent` keeps the sandbox available between messages. Its entrypoint waits for input without prompting the model. The operator can restart independently.
- Persistent workloads yield to manual, scheduled and delegated work after pending inbox deliveries finish. The controller restores the inbox run when the queue empties. Suspension drains inbox deliveries. A mode edit takes effect on the next execution. External clients manage their own sessions and can disconnect during retirement.

The controller sets `spec.persistent` on its inbox AgentRuns. Leave this unset on ordinary invocations. A running inbox indicates availability and can be idle. Grove shows the configured mode in Tree and Runs details.


### Run admission and loss recovery

Set the waiting limit on the Agent. For example, this fragment permits one active run and two waiting runs.

```yaml
spec:
  maxQueueDepth: 2
```

The operator admits work in reservation order per agent UID. Manual, scheduled, delegated and wake runs share the limit. Messages in an inbox are separate. A run can start immediately when the agent is available and the queue is empty. Zero disables waiting. Omit the field for unlimited waiting. A suspended agent cannot start work, so accepted arrivals consume waiting slots.

Kubernetes accepts AgentRun objects before the controller processes them. Check status for `Queued`, `Suspended` or `Rejected` with reason `QueueFull`. A full queue rejects the incoming run. Resubmitting a rejected UID cannot start it. Lowering the limit preserves existing reservations and prevents further growth until the queue drains. On first installation, pending objects without reservations go through admission. Review backlogs before enabling a limit or resuming schedules.

A run stays in `Provisioning` while the sandbox starts. The operator checks that the matching Pod is running, its agent container has started and OpenShell reports a ready sandbox with a main process. The authenticated harness then claims the launch. One SQLite transaction records the claim, consumes the wake if present and moves the run to `Running`. A restart preserves the attempt and its deadline. An unclaimed attempt that disappears or exceeds five minutes can be replaced with a fresh credential after backoff. Late claims from the old attempt are rejected.

Once the claim commits, even a lost launch response cannot cause automatic replay. A failed lookup prompts fresh Kubernetes reads for the Sandbox and its pod. When both are absent the operator records the time in SQLite and reports `Unknown`. A second confirmed absence at least 60 seconds later begins cleanup. Observing the workload resets the timer. API errors cannot confirm loss. After cleanup the run becomes terminal `Lost` and releases its slot. The original invocation never restarts. Its external effects may remain unknown. Review any queued work before rolling out recovery to an agent with a backlog.

Prometheus exposes `agent_operator_queue_depth` and `agent_operator_queue_rejections_total` as deployment totals. The rejection counter counts distinct run UIDs rejected for capacity. Alert on depth and increases in rejections independently. They may concern different agents. Use the affected agent’s AgentRun phases and reasons to investigate individual runs.

The operator records metrics in memory after successful writes. Prometheus retains history. Use rates or increases for counters, which reset on restart. At startup, the operator restores queue depth, unread messages, run phases and delivery phases from durable records. This one-time aggregation scales with retained records. Check that `agent_operator_gauge_recovery_success` is 1 before relying on these gauges. Scrapes read process memory without acquiring the store lock. See [operator storage](../docs/operator-storage.md) for lock latency metrics.

For local commits, publication retries and reader permissions see [private agent memory](../docs/repository-routing.md).



### Per-run MCP tools

`AgentRun` and `AgentSchedule` accept the same optional `spec.invocation.tools` selection. For example, a run that only needs to customize its agent’s appearance can use this spec.

```yaml
spec:
  invocation:
    agentUid: "<agent UID>"
    task: "Choose a look for yourself in Grove."
    tools: [agents.get_self, agents.update_avatar]
```

Omit `tools` to inherit all authorized MCP methods. Use `[]` to publish none. Each entry names one exact `server.tool` with no wildcards. Unknown and unauthorized methods contribute nothing. The operator snapshots the selection at run admission. Each schedule tick copies its current selection, and each delegated invocation has its own selection. The tools service publishes only the intersection with granted methods and removes empty servers. The operator also checks calls to agent actions against the selection. Internal permission and memory seed requests still run during setup.

This controls MCP discovery and invocation. Capabilities, provider credentials, built-in Codex tools and task completion requirements remain unchanged. Use profiles and capabilities to set the authority of a child. Apply the CRDs and update the operator and sandbox images before relying on a selection.

### Finding a capable ancestor

`agents.find_ancestor` starts at the caller’s immediate owner. It follows owner UIDs and stops at the first enabled agent matching the entire request. The caller and siblings are excluded. Each step reads one Agent by name and verifies its UID. Cost grows with distance up the ownership chain, independent of fleet size.

| Arguments | Finds the nearest ancestor that… |
| --- | --- |
| `{"capabilities":["message.send"]}` | Holds the named capability |
| `{"capabilities":["message.send"],"delegatable":true}` | Can create a child with that capability |
| `{"capabilities":[],"delegatable":true}` | Can create a child with no capabilities |

Use capability names from `agents.get_self`. Possession uses exact grants. Delegation applies the same depth and transfer rules as `agents.create_agent`. The result is `{"ancestor":{"id":"…","name":"…","distance":1}}` for a matching parent or `{"ancestor":null}` when the chain ends without a match. A missing or replaced owner or a detected cycle interrupts the lookup. Discovery sends no messages and grants no authority. Later operations check permissions independently.

### Temporary children

`agents.spawn` with `temporary: true` creates a child for exactly one run. Select explicit tools and omit all memory seeds and delegation grants. For advice use `tools: []` and request the answer as the final result. For actions, specify the necessary tools and transferable capabilities. Read `agents.run_status` with the returned run UID. The controller retires temporary children after terminal runs and recovers interrupted launches. The run history remains available. Ordinary spawns keep their existing lifecycle.

Mailbox reads include `temporaryChildren`, the number of active temporary children of the selected agent. This uses an owner index and keyed run lookups. It does not require listing agents or retained runs.

### Named children and forwarding

`agents.create_agent` accepts an optional `name` and `access`. Choosing either requires an unseeded child. Names are unique lowercase DNS labels up to 63 characters. Deployment bindings, shared clients, the root and the `child-` and `anon-` prefixes are reserved. Normal creation without a name keeps the generated identity. The caller becomes both owner and creator. Creation alone does not start a run.

```json
{
  "name": "reviewer",
  "definition": {"instructions": "Review release notes.", "capabilities": []},
  "access": {"message": 42, "role": "operator"}
}
```

Use an incoming human message ID for `access.message`. For delegated requests, `agents.send_message` accepts `forward` with an incoming human message ID. The sender must hold `message.send`. Grove appends the stored text to the sender’s recommendation, records the original message ID in the same transaction and enforces the 32 KiB limit and hop budget. The recipient uses the new incoming ID for access and replies to the forwarding agent. Only one forward is supported. The caller cannot select the grantee by name. See [individual child grants](../docs/access.md#individual-child-grants).

Configure acceptance criteria in the deciding agent’s `spec.definition.instructions`. For example, “Approve documentation assistants. Decline requests for infrastructure access. Explain any change to the requested access.” These are instructions to the model. Use capabilities, revocations and tool selection to enforce limits. The CLI asks agents to accept valid requests by default. Routing and decisions are agent actions. The controller enforces creation and delegation independently.

Roll out the controller and native tools together before using these options. Custom tool adapters must expose the same arguments and authorization checks.

### Appearance

`agents.update_avatar` edits only the caller’s Agent metadata. `agents.get_self` includes resolved avatar and portrait features and their explicit overrides. See [Grove](../agent-tui/README.md) for examples.

`agents.pin_doodle` sets one named bitmap on the authenticated Agent. The operator fixes the annotation prefix to `doodles.agents.grove/` and checks the UID and resource version on every edit. A run can enumerate its own pins through `agents.get_self`. Drawings are public to readers of the Agent resource.

For a rejected drawing, the operator returns HTTP 422 with a public correction hint. The tool reports `invalid_bitmap` for pixel or shape errors and `invalid_input` for key and slot errors. Correct the indicated field and resubmit. The existing drawing stays in place until the edit succeeds. A denied call gets no validation details. Receipts and tool metrics retain the diagnostic code without the drawing or hint.

### Invocations and schedules

The agent supplies an identity, home, capabilities and standing instructions. An invocation supplies the task and any completion requirements. An unrelated invocation of the same agent has no implicit checklist. Each schedule tick copies the full invocation into an AgentRun, resolving an inline definition to its durable UID.

- `task` is the current assignment. `taskName` selects the matching task guidance and private task summary. The prompt hook loads the agent summary and personality across tasks and chats.
- `requirements.requiredCalls` lists successful MCP calls. Repeating an entry requires separate calls. A pipe separates alternatives. Argument suffixes and `requiredDiagnostics` depend on harness support. The example Codex harness rejects both. Every required call must have an option in the selected tool list when one is supplied.
- A Kubernetes administrator can supply `invocation.instructions` for a different assignment in place of the standing instructions. This field is unavailable through agent delegation and schedule editing tools. It does not alter permissions.

Routine history is recorded only for the registered task on its own agent. The operator keeps individual run receipts for other assignments. Tools record [MCP execution history](../docs/contracts.md#tool-history) through the configured tools sink.

An AgentRun invokes an existing agent by spec.invocation.agentUid or materializes spec.invocation.inline once. An AgentSchedule accepts the same invocation plus cron and timezone. For example, this anonymous schedule uses one durable identity across ticks. Applying it would enable recurring execution.

```yaml
apiVersion: agents.grove/v1alpha1
kind: AgentSchedule
metadata:
  name: directory-monitor
  namespace: grove
spec:
  cron: "0 9 * * *"
  timezone: America/Los_Angeles
  invocation:
    inline:
      instructions: "Review directory advertisements. Report suspected abuse to your parent."
      capabilities: [message.send]
    task: "Review the directory and record what you inspected."
```

A schedule evaluates the current minute only. Missed ticks are skipped. Duplicate ticks use the same run name. Inline resources derive generated names from the originating UID. A deleted target cannot be silently replaced by a namesake. Delegated schedules run under the target's current grants. Self-schedules also require the target to retain `agents.scheduleSelf` at each tick. Review existing scheduled tasks before expanding target permissions.

## Authority and storage

The [compiled profiles](src/profiles.rs) include isolated, messaging, self-scheduling and orchestration. Resolve by union with literal capabilities and subtract exact revocations. The orchestration profile grants delegate:3, agents.manage and agents.schedule. A delegated invocation must fit the parent's transferable grants. A lower-privilege task gets a separate identity. The API caps concurrent child runs at three per parent run. This limit does not bound the total number of durable agents or schedules.

| Literal | Effect | Transferable |
|---|---|---|
| message.send | Send or reply to another known agent | Yes |
| directory.publish | Publish own Markdown advertisement | Yes |
| directory.history | Inspect changes to directory entries, including removed text | Yes |
| delegate:N | Create and invoke children, with positive depth up to 255 | Only at lower depth |
| memory.readDescendants | Read published Markdown in the current subtree | Yes |
| memory.cloneDescendants | Seed new children from published descendant documents | Yes |
| agents.manage / agents.manageAll | Manage owned agents / administer other agents | No |
| agents.scheduleSelf | Create and manage recurring invocations of the same agent | No |
| agents.schedule / agents.scheduleAll | Create and manage owned schedules / administer schedules | No |

The `self-scheduling` profile exposes `schedule_self(cron, timezone, task)` plus schedule listing, modification, and deletion. The caller's authenticated agent UID supplies the owner, creator, and target. The self-scheduling grant only covers schedules where all three match. Removing the grant suppresses future ticks. Restoring it makes unsuspended schedules eligible again. Scheduled runs share the agent's home and current permissions. The task should contain all necessary context because each tick starts a new invocation.

Each tools sandbox authenticates to POST /v1/call through its run-specific OpenShell provider. An opaque bearer token resolves to the agent and run UIDs through its digest. The controller renews its five-minute lease while the worker is active. Tool discovery reflects granted actions and the server independently checks authority. The agent sandbox receives no provider. Only Shepherd can moderate advertisements, revoke or restore capabilities, list all active runs and cancel individual runs. No agent can modify itself.

Inbox metadata is FIFO. History spans runs. Reading a message acknowledges it in the same transaction. Thread reads acknowledge only their returned page. A dormant recipient gets a coalesced wake. Follow-ups during a one-shot wait for the next run. Persistent workloads receive new messages through a durable outbox. The harness acknowledges human input after submission and can steer an active conversation. Agent-only notifications use a separate ephemeral thread with a one-minute cooldown. The default budget is eight hops.

Creators may seed from explicit Markdown, their own published snapshot or an authorized descendant. See [selection and ownership checks](../docs/repository-routing.md). The child's tools apply an independent copy once. Protect SQLite and its backups because they contain seed data and messages.

## Verification and limits

[Authority](src/authority.rs) checks the delegation subset and depth rules. [Lifecycle](src/lifecycle.rs) uses Anvil's StateMachine, Action, invariant and weak fairness rules. Verus checks the executable decision against the transition model. Every modeled run authorizes launch at most once. Cleanup eventually reaches the corresponding terminal state assuming continuously enabled cleanup eventually succeeds. No assumption forces model execution to terminate.

The [adapter](controller/src/runtime.rs) binds separate per-run OpenShell providers to the runtime and tools. Only the runtime calls `POST /v1/runtime`. Its grant resolves to one immutable agent and run. All operations after launch must also match the sandbox and main process recorded from OpenShell. The [handoff code](controller/src/artifacts.rs) uses SQLite for persistence.

| Operation | Semantics |
| --- | --- |
| `launch` | Claim the instructions and optional wake once the instance is bound. When binding is pending the operator waits up to four seconds for a committed OpenShell binding, rechecks the credential and instance, and otherwise returns `starting` for retry. |
| `events` | Receive an SSE delivery ID, including outstanding offers on reconnect. |
| `claim` | Claim the specified delivery once and receive its input. |
| `accept` | Acknowledge submitted human input by message ID. Peer messages remain unread until explicitly read. |
| `result` | Commit evidence or a final delivery outcome. An identical retry is safe. |

An on-demand workload checks its evidence and publishes a result before exiting. Its exit code determines success. A persistent workload submits a final receipt for each accepted invocation. A missing or replaced process puts unresolved work in `Unknown`. Provisioning and cleanup retry with backoff. Never automatically replay an ambiguous claim.

The [identity and delivery model](src/identity.rs) checks approval boundaries, management versus interaction permissions, protected targets and delivery transition ordering. Subject resolution and label matching are tested in the controller. SQLite transaction ordering, correct authentication and durable I/O are assumptions of the model.

Kubernetes, SQLite, the credential proxy, external side effects, agent code and the controller adapters remain outside the proof. The temporal proof is local to a run. Cluster-wide convergence and exactly-once external effects are not established. Kubernetes and SQLite have independent commits. A failed multi-step creation may leave a durable child or pending seed. Inspect state before repeating requests. Run history, messages, homes and archives have no automatic retention limit.

## Live observations

### Authorized fleet view

Enrolled clients open `GET /v1/fleet` on loopback port 9102 using the same mTLS credentials and server name as the mailbox. This listener has a separate connection limit from management requests. The operator shares its [authorization indexes](../docs/access.md) and their GroveGroup and GroveRoleBinding watches with the fleet listener. Changes invalidate subscriptions for both the old and new subjects. A watch failure or relist requires all viewers to resynchronize. The chart grants the operator watch access to those two resources.

The [display protocol](src/fleet_view.rs) represents Grove agents, runs and schedules. Each connection starts with `fleet.snapshot`. A subsequent `fleet.changed` carries complete updated display rows and removed UIDs. The stream omits launch instructions, task bodies and raw Kubernetes objects. `message.sent` carries a link only when the viewer can see both endpoints. A human can see their own endpoint.

The subscription starts under the same lock as the initial index read. Normal updates select by UID. A visibility change also selects that agent's dependents. The initial snapshot costs one pass over the current inventory per connection. An expired watch, broadcast lag or a relevant access change ends the stream. Reconnect to obtain current state. Message pulses are ephemeral. Archive pages use the separate `history` request.

### Administrative events

The operator serves SSE at `127.0.0.1:9099` in its pod. A subscriber supplies a nonempty comma-separated selection on connect, for example `GET /v1/events?types=message.sent,run.finished`. Unknown names, empty selections and extra query fields return HTTP 400. Each SSE frame carries an event name and a JSON data object.

| Name | Data fields | Publication point |
| --- | --- | --- |
| `message.sent` | `id`, `source`, `destination`, `sentAt` | SQLite commits a send or reply. The timestamp is in Unix seconds. |
| `agent.spawned` | `owner`, `agent` | Kubernetes confirms an Agent created through the operator. |
| `run.started` | `agent`, `run` | The operator commits entry into Running. |
| `run.finished` | `agent`, `run`, `outcome` | The operator commits entry into Done after cleanup. |

Agent and run references are UIDs. The message ID is the SQLite row ID. Delivery to an observer leaves the recipient's unread state intact. Administrative CRD writes outside the operator do not produce spawn events.

[Grove](../agent-tui/README.md) uses a Kubernetes port-forward directly to the pod. The trust boundary includes local processes in the operator pod and users authorized to port-forward to it. This permission grants broader access than observing events. Keep it restricted to trusted operators. The listener has no Service port, agent route, forwarded identity headers or application bearer token. Do not expose it through a shared proxy.

The single operator process uses a 256-entry broadcast buffer across event types. Subscriptions start at the live edge. Late or disconnected clients miss events. A lagged receiver closes on its next poll. Clients reconnect with a new selection and refresh their resource snapshot independently. There is no replay cursor. Keep the single replica and Recreate strategy. Multiple writers would require coordinated state, fencing and stream routing in addition to leader election.

[The Verus model](src/events.rs) verifies admission given a trusted observer decision, filter membership and exact projection from immutable metadata. The receiver proof establishes that emitted positions are strictly increasing and refer to matching committed facts. The log is proof state only. Kubernetes access control, socket provenance, the post-commit hooks, serialization and Tokio delivery remain trusted adapters. The model makes no end-to-end delivery guarantee.

## Live client access

[Grove](../agent-tui/README.md#live-codex-chat) authenticates its device to the operator and requests a five-minute OpenShell token for a running agent. The operator checks [workspace-wide authorization](../docs/access.md), the user, device, live run, process and exposed service. Grove establishes a TLS WebSocket through its own Kubernetes port-forward to the OpenShell gateway. The operator never carries the chat stream. [Companions](../docs/contracts.md#companions) have independent connections.


## Human mailboxes

The controller stores the Grove CA, users, devices, enrollment requests, immutable audit events and signing key in the operator database. Protect the volume and backups as signing credentials. The CA lasts ten years, server certificates rotate daily, and client certificates last 90 days. Each device generates its own key. The controller uses the CSR public key and assigns a user identity after approval.

[Enrollment](../agent-tui/README.md#human-messaging) uses Kubernetes port-forwarding to the controller's loopback port 9101. Before enrollment, only requesting a certificate and retrieving its public result are permitted. Approvals, device changes and token issuance require the authenticated listener.

Clients use a Kubernetes port-forward to operator loopback port 9100 with mutual TLS and server name `mailbox.internal`. Each connection carries one request and one response, each a four-byte big-endian unsigned byte length followed by UTF-8 JSON. The operator validates the peer certificate and resolves its fingerprint to a registered human on each request. It accepts no sender field.

- Read with `{"name":"reviewer","uid":"<agent UID>","after":0}`. The response contains human, enabled and messages. Each message is a pair of header and body. Reading acknowledges returned incoming messages. Continue after the last ID for pages of 50.
- Add a nonempty body of up to 32768 bytes to send. The response contains the committed ID in sent. A send starts or continues the human and agent pair’s thread. Human sends are delivered individually in order. The operator passes the body to a waking task over its private launch stream.
- For an independent conversation include the same `conversation` value on reads and sends. Generate a random 32-character hexadecimal string per conversation. The operator scopes it to the authenticated human and agent UID, and stores the root on first send. The harness receives this key alongside the authenticated sender and manages its own runtime state. Omission selects Main. Only Main supports reset.
- Each read returns a `cutoff` for the current conversation. Include it on subsequent writes (default zero). To start fresh send `reset: true` with the selected name, UID, current cutoff and last displayed ID in `after`, omitting the body. The operator checks that history is current and pending human messages have been acknowledged. It advances the cutoff for this pair. The next Main send creates a new root and a fresh conversation key. Late replies stay with their original root.
- Every enrolled human may contact every enabled valid agent. An agent can reply to an incoming human message ID. Initiating agent conversations and replying to another agent require message.send. Live access requires a separate gateway grant. Message event metadata includes the human ID.

### Telemetry and mutation load tests

Run from this directory. Both commands use synthetic state and require no cluster.

```sh
CARGO_PROFILE_TEST_OPT_LEVEL=2 cargo test --locked --manifest-path controller/Cargo.toml telemetry_scaling -- --ignored --nocapture --test-threads=1
cargo test --locked --manifest-path controller/Cargo.toml stress_pair_gate -- --ignored --nocapture
```

The operator benchmark invokes the metrics handler against in-memory SQLite with one transition per synthetic run and empty queues. Compare fixed and increasing owner counts at the same run count. The archive benchmark initializes a membership index with 1% pending publication, then measures two active writers. It excludes the initial scan and checks the number of filesystem probes. Set `TMPDIR` to select the filesystem. Each case measures 20 samples after one warmup. The mutation test uses a four-slot gate, overlapping owner and peer keys and a synthetic five-millisecond hold. It checks exclusion, completion and permit recovery. It measures local scheduling only.
