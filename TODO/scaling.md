# Scaling one Grove deployment

Measure stored agents, active agents, launches per second and messages per
second independently. Keep deployment-specific infrastructure in the caller.

## P0 — tool routing and isolation

- [x] Give each run a dedicated tools sandbox and support [direct MCP](../docs/direct-mcp.md)
  between OpenShell supervisors. Direct pairs use independent Services and ingress
  policies. The operator verifies each pair during launch.
- [x] Scope ingress withdrawal to the physical peer and check resource versions.
- [ ] Measure operator-side sandbox creation under churn.
- [x] Repeat live neighbor replacement under continuous traffic. Zero of 449
  requests failed across two waves. Cross-pair checks passed after each wave.
- [x] Expose the default MCP application at tools sandbox creation. Two live
  replacements reached inventory in 31 and 819 ms from the first probe without
  HTTP 502s. Keep checking actual inventory independently of pod readiness.
- [ ] Measure the remaining DNS delay between Service creation and successful
  resolution by the paired agent.
- [x] Exercise live tools traffic during [operator restart](../e2e/README.md#tools-continuity).
- [ ] Repeat peer replacement under traffic to an independent pair and check stale access after cleanup.

## P1 — independent capacity

- [x] Register Gitea servers, pin or balance new repository assignments and set
  capacity limits in the [built-in controller](../docs/repository-routing.md).
- [ ] Test two live servers with independent storage. Verify restore and draining.
- [ ] Evaluate location labels as optional filters for automatic repository selection.
- [x] Keep local history on each dedicated home claim.
- [ ] Measure asynchronous mirror lag across many short runs and test recovery.
- [x] Instrument operator SQLite lock wait, benchmark message commits and
  define the [concurrent backend contract](../docs/operator-storage.md).
- [x] Keep only pending work in the AgentRun watch. Persist resident generations
  and activity on Agents, index archived revision references and page history on demand.
- [x] Reconcile affected agents, schedules and runs by UID. Test expired watches
  and benchmark [idle fleet updates](../agent-operator/README.md#local-checks).
- [x] Bound concurrent [reconciliation](../agent-operator/controller/src/watch/dispatch.rs)
  by agent UID. Block Kubernetes status writes and verify same-agent serialization,
  coalescing and unrelated-agent progress as soon as a slot frees up.
- [x] Compare live status repair with one delayed write and 16 independent
  neighbors. Over six delayed bursts at each width, neighbor p95 was 1,057,
  65, 41 and 48 ms at 1, 4, 8 and 16 slots respectively. All widths issued
  one Kubernetes request per repair. The benchmark excludes sandbox launch.
- [x] Scope child admission to the parent run and schedule operations to their
  owner or UID. [Regression tests](../agent-operator/controller/src/tests/scoped.rs)
  compare Kubernetes requests with zero and 2,048 unrelated runs and schedules.
  Owner listings still cost one live read per owned schedule. Administrator
  listings page Kubernetes reads and assemble the full response in memory.
- [x] Resolve missing agent bindings by UID without a fleet list. Exercise
  delayed creation and same-name replacement.
- [x] Index active-run pages and transition times. Compare SQLite VM work
  before and after adding 20,000 completed runs.
- [x] Use watched revision references and journal pins during collection.
  Test interrupted status publication with 2,048 unrelated live runs.
- [x] Release SQLite during Kubernetes writes in tool dispatch, submission
  and reconciliation. Block a revision POST while another agent reads and submits.
- [x] Measure [AgentRun watch recovery](../agent-operator/README.md#local-checks)
  using live Kubernetes lists with fixed residents, isolated reconciliation and client peak RSS.
  Exercise 10,000 and 100,000 records on a disposable API.
- [x] Apply replacement lists incrementally. Keep unchanged workers and timers,
  preserve pre-watch creates, and recheck overdue UID lookups after watch recovery.
- [ ] Measure in-pod peak RSS and convergence with live writes at larger history
  sizes. Include concurrent expired watches across resource types.
- [x] Coordinate tools creation and teardown by [owner and peer name](../agent-operator/controller/src/runtime/pairs/gate.rs).
  Admission runs within AgentRun startup and verifies the pinned revision.
- [x] Exercise one and two simultaneous resident replacements on a live Kata
  installation. Stress the mutation gate separately with up to 1,024 tasks.
- [x] Verify overlapping Kata startup with eight reconciliation slots and four
  sandbox mutation permits. For two concurrent new agents, each tools pod
  appeared within 0.5 s of its owner pod. All four pods were Ready by 11.4 s.
  For three returning agents, two tools creates waited for permits and all six
  pods were Ready by 9.4 s. Pod readiness does not measure MCP availability.
- [x] Validate the selected home UID and layout during tools admission.
- [ ] Test live launch widths above the configured mutation limit. Measure slow
  gateway reads during inventory refresh, audit duration and policy writes.
- [ ] Measure the operator's admission and policy update throughput under
  churn. Evaluate partitioning by workspace if independent pairs block one another.

## P2 — placement and shared services

- [ ] Make compute placement topology-aware. Account for home, archive and tools
  volume constraints. Test cross-node placement with ReadWriteOnce storage.
- [ ] Evaluate registering multiple OpenShell workspaces. Bind workload identity,
  provider selection, routing and cleanup to the assigned workspace.
- [ ] Measure shared directory and knowledge read fan-out and write contention.
  Evaluate local reads or replicas with explicit freshness guarantees.
- [x] Validate [automatic wake enrollment](../docs/wake-gateway.md) on a live cluster.
  Exercise creation, suspension, deletion and same-name replacement without a Helm upgrade.
- [x] [Measure telemetry](../agent-operator/README.md#telemetry-and-mutation-load-tests)
  with fixed agent count, distinct agent identities and increasing archive membership.
- [x] Export deployment totals for queue depth and rejections. Serve scrapes
  from process memory without acquiring the operator store lock. The synthetic fixture checks that series count stays bounded at 100,000 owners.
- [x] Index publication markers from membership and writer activity. Expose
  collection success and snapshot time. Two active writers require two steady
  state probes at 100,000 members.
- [ ] Measure write overhead and concurrent message and
  admission latency under scrapes. Validate alerts against deployment totals.
- [ ] Bound active peer statistics collection time and measure mirror registration
  and watch recovery after a controller restart.
- [x] Trace cold Kata WebSocket startup. OpenShell accepted TLS before
  Codex listened. Direct clients saw HTTP 502 and multiplayer clients saw EOF.
  With [startup retries and delayed proxy acknowledgement](../docs/wake-gateway.md#cold-starts),
  two paired cold wakes passed without sending a turn. Each gateway also
  completed a single-attempt proxy check through the loaded application.
  Direct clients can reuse the grant after a confirmed admission. A lost
  admission reply still ends the attempt.

## Validation

Use isolated deployments and synthetic agents. Vary one dimension per run. Record
p50/p95/p99 latency, errors, queue depth, CPU, memory, storage I/O and Kubernetes
API calls. Compare before and after adding capacity, including a fixed active fleet
with increasing idle population. Separate inference time from Grove overhead.
