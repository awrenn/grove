# Operator state and scaling checks

Grove serializes access to one SQLite store per operator. Prometheus exposes
`agent_operator_db_lock_wait_seconds_total` and
`agent_operator_db_lock_acquisitions_total`. Divide the rates over the same
interval to estimate mean wait per successful acquisition. The interval starts
when requesting the application mutex and ends when it is acquired. A single
acquisition can contain multiple SQL statements or transactions.
Use the histograms `agent_operator_db_lock_wait_seconds` and
`agent_operator_db_lock_hold_seconds` to distinguish time waiting for access
from time spent inside the critical section. Both use seconds, with buckets
from 10 microseconds to 10 seconds.

Tool mutations acquire the affected agent keys in UID order. Revision creation
uses a key per agent, and anonymous creation uses the originating run or schedule
UID. The operator releases SQLite before making Kubernetes requests. A slow
revision write can delay other revisions for the same agent. Independent agents can
reconcile concurrently. The operator serializes work for the same agent and processes its selected runs in order.

The operator counts scheduled retries in
`agent_operator_reconcile_retries_total` by reason (`conflict` or `error`).
A Kubernetes version conflict waits for the watch update or the two-second
retry deadline. The operator never forces a stale write. If a live read
confirms that the same UID already has the expected archive labels and no
operator finalizer, it releases the local revision pin and increments
`agent_operator_duplicate_archives_total`. These process counters reset on
restart. Check the Prometheus target's `up` series before interpreting gaps.

The active-run page reads a partial index of running and provisioning runs and
looks up the earliest transition for each returned UID. Later pages still skip
the requested number of active runs. Startup creates indexes for active runs,
transition times and superseded revisions. The first index build costs work
proportional to stored history. The operator records names by immutable agent
UID when pinning revisions and finalizing agents.

## Local measurements

Run from `agent-operator/controller`. For SQLite, set TMPDIR to a directory
on the storage class under test. Each trial creates its own temporary database.

```sh
cargo test --locked message_throughput -- --ignored --nocapture
cargo test --locked mixed_contention -- --ignored --nocapture
cargo test --locked update_cost -- --ignored --nocapture
```

The first benchmark commits 1,024 synthetic messages across 64 destinations
at each concurrency level. It verifies row counts and reports commit throughput,
mean mutex wait and end-to-end latency percentiles. Storage latency and SQLite
durability settings affect these results. The mixed benchmark pairs 1,024 messages
with 1,024 queue admissions for 64 busy agents using the operator schema.
It encodes the in-memory metrics every 16 pairs and verifies the queue and
message counts. Latencies include mutex wait and durable SQLite writes.
The workload excludes Kubernetes and model execution. The final test measures
one watch update and the reconciliation snapshot with one active run and varying terminal
history. It excludes Kubernetes transport, SQLite and workload execution.

## Contract for a concurrent backend

- Serialize admission per agent. Check suspension, active ownership, queue
  depth, FIFO position and prior rejection in the same transaction as the
  resulting reservation or rejection. Retrying the same run UID must return
  its committed decision without spending another slot.
- Bind each run to one agent UID, caller, resolved revision and grant set.
  A stale worker cannot mutate a newer run. Persist launch ownership before
  handing execution to the harness. Recovery must distinguish pre-launch
  retries from uncertain outcomes after handoff.
- Commit each message and its thread relationship together. Keep inbox state
  per recipient across invocations. Record receipts only on an authorized read.
  Publish notifications after commit and recover unread work from durable state.
- Keep ownership changes, delegation checks and capability revocation consistent
  with the identity used at admission. Preserve atomicity under concurrent
  requests, including requests served by different operator processes.
- Validate with simultaneous admissions at the queue limit, duplicate run
  requests, interrupted handoff, concurrent reads and restart after commit.
  Run the existing lifecycle, messaging and identity tests against each backend.
