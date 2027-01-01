# Grove engineering rules

## Keep work scoped to the affected agent

- Start with the Agent UID, run UID and physical resources involved. Follow only the dependencies required for that operation. Apply the same boundary to reads, retries, cleanup, authorization, failure handling and telemetry.
- A change or failure for one agent must leave unrelated agents and their routes available. Fail closed for the affected resource. Verify identity and ownership before mutating it.
- Avoid full-fleet lists, history scans, filesystem walks and global invalidation on routine paths. Prefer keyed lookups, watch deltas, incremental counters and bounded work queues. A scrape must not enumerate agents.
- Reserve fleet-wide work for explicit fleet operations, initialization, recovery or a justified audit. Explain why it is necessary and bound its cost with pagination, concurrency limits or incremental batches.
- Test churn with an unaffected neighbor. Check that increasing idle population or retained history does not increase per-agent work. Document remaining scaling limits.
