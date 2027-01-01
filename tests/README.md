# Grove review checks

Run `make test` from the repository root. The local tests use fake Kubernetes clients, rendered charts and loopback connections. See the [local check prerequisites](../CONTRIBUTING.md#local-checks). To run just the architecture checks:

```sh
cargo test --locked --manifest-path tests/architecture/Cargo.toml
python3 -B -m unittest discover -s tests -p test_architecture.py
```

## What to check when changing a boundary

| Rule | Automated evidence |
| --- | --- |
| Each agent owns its home. Core tools write that agent's memory and history. The agent gets private writes and a read-only memory view. | Controller `runtime::plan::split_tests` compares two dedicated homes and two preallocated homes, rejects stale pins and checks extension grants. `test_pool.py` rejects multiple agents per shard. |
| Authorize descendant memory reads and clones against live ownership. | `descendant_memory_reads_and_clones_follow_live_owners` checks grant and ownership changes. `test_architecture.py` restricts the mirror controller's state mounts. |
| Keep work local to the requested agent, including revocation, retries, cleanup and telemetry. | `tests::scoped` compares Kubernetes requests with 0 and 2,048 unrelated runs and schedules, tests retained history, and checks scrapes while SQLite is locked. `runtime::pairs::scheduler` exercises blocked and failing neighbors. |
| Keep network and filesystem waits outside shared locks. | The scoped fake client checks database availability on Kubernetes requests. The Rust source checks flag waits and direct filesystem calls under named mutex guards. A keyed operation lock serializes conflicting changes. The adapter's single stream must serialize each request with its matching response. |
| Use keyed catalog lookups for tool execution. Walk the owner chain for capability lookup. | The Rust checks flag direct catalog iteration in dispatch. The tools discovery and dispatch tests check allowed actions. `find_ancestor_matches_live_grants_along_only_the_owner_chain` exercises actual ancestry. |
| Keep the direct tools route per run. Avoid pod exec, extra proxies and unreviewed reuse of controller images. | `runtime::direct` tests per-run authorities. Chart tests inspect RBAC, service ports, workload images and controller arguments. Client-side port forwarding and explicitly configured network listeners remain supported. |
| Prefer scoped events to polling. Keep active connections independent of unrelated account changes. | Controller watch, fleet stream and gateway disconnect tests cover watch recovery, filtered updates, forced disconnect and stale identities. TUI event tests check snapshot decoding and balancing across ready replicas. |
| Keep the backend independent of the harness, deployment and wizard UI. | Portability tests check for known client dependencies, local project paths and Python in the tools runtime. The controller tests cover generic temporary agents and delegated capabilities. |

## Limits

The Rust visitor counts syntactic list calls in the controller and tools. Existing exceptions cover explicit listings, recovery, and filtered metadata probes. Before changing an exception, check its selection, pagination and frequency. Add a request-count test with an unaffected neighbor when changing a routine operation.

Source checks cannot establish complexity, infer every lock lifetime, expand macros, follow indirect I/O or prove the absence of network hops. Review helpers, SQL query plans, new subprocesses, migration logic and custom deployment overrides separately. Check node placement, effective mounts, WAL behavior, real network paths and startup latency on a disposable cluster using the [end-to-end matrix](../e2e/README.md).
