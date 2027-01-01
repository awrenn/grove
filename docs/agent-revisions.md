# Agent revisions

An Agent owns its identity, desired configuration, home and mailbox. Each execution uses a single immutable AgentRevision. Editing the Agent configures its next execution. The edit leaves existing connections and work alone.

## Inspect an agent

Start with the Agent in your Grove namespace.

```sh
kubectl get agent reviewer -o yaml
```

| Status field | Meaning |
| --- | --- |
| `latestRevision` | Most recent configuration selected for a run, including a queued or failed run |
| `activeRevision` | Configuration currently occupying the execution slot |
| `activeRun` | UID of the run occupying that slot |
| `configurationCurrent` | Whether the active configuration, or the latest one while idle, matches desired inputs |
| `phase: Invalid` and `reason: InvalidConfiguration` | Desired inputs failed validation. An older run can still be serving |

The pointers appear after reconciliation. Each revision reference carries a name, Kubernetes UID, per-agent number and SHA-256 digest. A revision number has meaning only within one Agent UID. An agent that has never run has no latest revision.

## Investigate a run

```sh
kubectl get agentrun "$RUN_NAME" -o yaml
revision=$(kubectl get agentrun "$RUN_NAME" -o jsonpath='{.status.revisionRef.name}')
kubectl get agentrevision "$revision" -o yaml
```

Check that the revision UID and digest agree with the run reference. Inspect the run's invocation for per-task instructions, tool selection and requirements. The revision records standing instructions, requested profiles, expanded capability names, model inputs and resolved inference configuration, isolation, harness settings, service destinations, companion definitions and credential references. The source Agent generation identifies the edit that first produced this revision.

Use digest-pinned images for reproducibility. The snapshot stores configured image references. A mutable tag can later identify different bytes. External ConfigMaps and Secrets referenced by companions remain external. Keep sensitive values out of instructions, options and framework settings. Restrict read access to revisions and the operator database.

For an audit event with a run UID, query the operator's retained journal. This also works after the Kubernetes objects are collected.

```sh
kubectl exec deployment/agent-operator -c controller -- agent-controller revision "$RUN_UID"
```

The result contains the original run spec and revision. Correlate the run UID with receipts and authorization records to determine what happened. A snapshot alone cannot establish which tools were called or which grants were valid at the time.

## Selection and access

The operator resolves a candidate when submitting a run. Direct Kubernetes submissions, including anonymous invocations, receive an operator-controlled `status.revisionRef` once their target identity is known. The controller pins queued work before execution. A run rejected before identity or configuration validation has no execution snapshot.

Consecutive identical inputs reuse the latest revision. A → B → A creates revisions 1, 2 and 3. The first and third digests match. Edits between runs coalesce. Changes to resolved deployment inputs can create revisions even if the Agent generation is unchanged. The single operator journals pending creates and recovers a lost Kubernetes response before assigning another number.

Invalid desired configuration blocks wake and leaves mailbox demand pending. A failure after selection retains the run's revision. An unchanged retry reuses it. For rollback, reapply the desired settings and check deployment inputs as well. Files, tool effects and revoked access remain outside revision history.

While an agent runs, the gateway and token issuer use its active service selection. Removing a service, changing its destination or adding a companion takes effect with the next execution. The gateway verifies the Service owner, run UID, revision and destination before connecting. Current role bindings, group membership, token and key revocation apply at admission. To close existing gateway streams as well, disconnect the user. See [gateway enforcement timing](wake-gateway.md).

## Retention and upgrades

Set Helm `operator.revisionRetentionSeconds` to the minimum age since supersession. The default of zero disables collection. The controller checks at most an hour apart and protects the latest revision and every revision referenced by a retained AgentRun, including terminal runs. Retaining every run also retains its revision. The SQLite journal has independent, indefinite retention. Back up the operator volume.

Apply the updated CRDs before upgrading the operator and gateway together.

## Run history

The operator watches AgentRuns with `agents.grove/archived!=true`. It records the maximum activity timestamp and advances the matching resident generation on Agent status before releasing the run finalizer. The resident name derives from the Agent UID and generation. Retrying cleanup or deleting a historical run cannot advance that generation twice.

At startup with retention enabled, the operator rebuilds its temporary pin index from the initial run watch and SQLite journal in batches of 128. The watch tracks references reported in status. The journal protects pins that have not reached status yet. Collection reads 32 superseded revisions per database page, verifies outstanding pins by run name and UID, and checks archived references with a label selector limited to one result. It defers deletion after repairing 16 stale pins for a revision in one pass.

Reserve the AgentRun labels `agents.grove/archived` and `agents.grove/revision` for the operator. Cleanup sets them together with finalizer removal. The revision label preserves the reference for retention checks until the run is deleted. Apply the Agent status schema before upgrading the controller. On the first reconciliation, completed runs without the marker require one pass through cleanup. Allow time and Kubernetes write capacity proportional to existing history.

The fleet request returns current work by default. Supply `"history": ""` for the first history page and pass the returned `continue` string as `history` for each subsequent page. A null cursor ends the list. Authorization and redaction apply to each page.
