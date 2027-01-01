# Agent revisions

Implemented in the [controller](../agent-operator/controller/src/revision.rs). See [selection, inspection and retention](../docs/agent-revisions.md).

Completed runs retain revision references after leaving the live watch. The
[scaling checklist](scaling.md) covers history pagination and watch recovery.

## Follow-up work

- [ ] Design an explicit cycle operation with graceful shutdown and escalation. Preserve workspace fencing across controller restarts. An ordinary configuration edit never requests a cycle.
- [ ] Link authorization decisions to run UIDs in [agent principals](agent-principals.md) and [credential lifecycle](credential-lifecycle.md).
- [ ] Consider an independent audit sink and retention policy for archived run configurations.
