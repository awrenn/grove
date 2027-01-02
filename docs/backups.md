# Operator database backups

A namespaced `GroveBackup` is a schedule. The operator reconciles one owned
Kubernetes CronJob per schedule. Each execution is a Job running
`agent-controller backup` from the operator image. The operator never mounts
the backup destination.

**Scope** — Each archive contains the operator SQLite database. It includes
private signing material, identity records, messages and queue state. The
directory Git repository, memory archives, Gitea, agent homes, cluster
objects and external provider credentials need separate recovery procedures.
A database snapshot alone cannot recreate a Grove deployment.

## Configure a destination

Each recovery administrator generates an age X25519 or SSH Ed25519 identity and keeps the
private identity outside the cluster. List only public recipients in Helm.
Age encrypts each snapshot once with a fresh file key and wraps it separately
for each recipient. **Any one listed person can recover the whole database.**
Removing a recipient affects future snapshots only. Keep previous private
keys for as long as their snapshots need to be recoverable.

```sh
umask 077
age-keygen -o recovery.agekey
age-keygen -y recovery.agekey
```

For an SSH recipient use a dedicated Ed25519 key for recovery. Register
the public key as a single string containing `ssh-ed25519`, one space and
the base64 key without its comment. Use the OpenSSH private key with
`age -d -i` when recovering. No SSH login access is required.

Install the matching Grove CRDs before enabling the chart feature. For
upgrades, include the new CRD from `chart/crds/agents.yaml` in the cluster's
schema rollout. In the deployment values, configure the approved PVC and
recipients. Use a dedicated claim in the same namespace.

```yaml
backups:
  enabled: true
  recipients: ["<first public age key>", "<second public age key>"]
  claimName: grove-backups
  createClaim: false
```

For Helm to provision and retain a new ReadWriteMany claim, set
`createClaim: true`, `storageClassName` and `size`. The filesystem must support
file locking, durable writes and directory rename. Allow UID and GID 10001
to create private files and directories. Ensure the operator node has
enough ephemeral storage for a complete SQLite copy per concurrent Job.

## Schedule

Apply a resource in the Grove namespace or declare the schedule through
`backups.schedules.<name>` in Helm with the same schedule, timezone,
suspended and retention fields. The chart supplies the destination.
Restrict schedule editing to trusted backup administrators. Changing
retention affects existing backups on the next successful publication.

```yaml
apiVersion: agents.grove/v1alpha1
kind: GroveBackup
metadata:
  name: nightly
spec:
  schedule: "0 3 * * *"
  timezone: Etc/UTC
  suspended: false
  destination:
    claimName: grove-backups
  retention:
    count: 14
```

The operator suspends the CronJob if the destination differs from the
approved claim. A scheduled Job runs on the operator's configured node
with a read-only mount of the operator PVC, local scratch space and a
writable destination. It has no mounted service account token. The chart
requests deny-all network policy for backup pods. Volume I/O is handled
by the storage driver.

CronJobs forbid concurrent scheduled executions, allow ten minutes of
start delay and limit Jobs to one retry and a one-hour deadline. A
filesystem lock also covers manually triggered Jobs. A hard-mounted
filesystem outage can delay pod termination. Investigate stalled Jobs
before removing storage. Suspending a schedule stops future launches.
Delete independently managed schedules before disabling the controller
to avoid orphaning their CronJobs.

## Run and inspect

Set `NS` to the installation namespace. Wait for the schedule to reconcile,
then inspect its status before launching a manual Job.

```sh
kubectl -n "$NS" get grovebackup nightly -o yaml
cron=$(kubectl -n "$NS" get grovebackup nightly -o jsonpath='{.status.cronJob}')
job="backup-check-$(date +%s)"
kubectl -n "$NS" create job "$job" --from="cronjob/$cron"
kubectl -n "$NS" wait --for=condition=complete "job/$job" --timeout=65m
kubectl -n "$NS" logs "job/$job"
```

Manual Jobs use the same template and retention policy. Their outcome is
visible on the Job. Schedule status and metrics come from the CronJob
and cover scheduled executions. Inspect `activeJob`, `lastAttempt`,
`lastSuccessfulBackup`, `observedGeneration` and `phase`. A scheduled
attempt can fail while the prior success timestamp stays unchanged.
Monitor these gauges by the `schedule` label on the operator metrics endpoint.

- `agent_operator_backup_last_success_timestamp_seconds`
- `agent_operator_backup_last_attempt_timestamp_seconds`
- `agent_operator_backup_active`
- `agent_operator_backup_reconcile_error`

An unset timestamp is zero. Alert on missing series or overdue success
according to the schedule. Verify the first archive before relying on it.

## Recover a database copy

The worker uses SQLite's online backup API, validates the local snapshot
with `PRAGMA integrity_check`, and streams age ciphertext to a temporary
directory. It compares the stored ciphertext with the stream checksum
before publishing the directory by rename. Each completed directory
contains `agent.db.age` and `manifest.json`. The manifest records the
format, timestamp, schedule UID, operator image, public recipients, SQLite
schema version, ciphertext length and SHA-256. The checksum detects
accidental damage. Keep the repository trusted and restrict writes.

Archives are grouped by schedule UID. Retention applies to completed
snapshots in that directory after publication. A recreated schedule has
a new UID. Interrupted writes may leave hidden partial directories.
Exclude those from recovery and inspect them separately.

On an isolated recovery machine, set `SNAPSHOT` to the selected complete
snapshot directory and `IDENTITY` to the corresponding private identity.
Use a fresh private directory on local storage.

```sh
set -eu
umask 077
work=$(mktemp -d)
manifest="$SNAPSHOT/manifest.json"
payload="$SNAPSHOT/agent.db.age"
test "$(jq -er .format "$manifest")" = grove-operator-sqlite/v1
test "$(jq -er .bytes "$manifest")" = "$(wc -c < "$payload")"
test "$(jq -er .sha256 "$manifest")" = "$(sha256sum "$payload" | cut -d' ' -f1)"
age -d -i "$IDENTITY" -o "$work/agent.db" "$payload"
test "$(sqlite3 -readonly "$work/agent.db" 'PRAGMA integrity_check')" = ok
sqlite3 -readonly "$work/agent.db" 'SELECT count(*) FROM named_agents'
```

Keep the copy offline until the run history, storage bindings, credentials
and corresponding cluster resources have been reconciled. Never overwrite
a live database or replay historical work. A replacement cluster must
also handle [identity transfer](contracts.md#agent-identity-and-replacement).

## Back up an individual agent

A namespaced `GroveAgentBackup` schedules encrypted file archives for one
existing Agent. Enable `backups` and configure the claim and recipients as
above. The operator needs both backup CRDs installed. Choose an agent that
has run at least once so it has a home and a memory repository.

```yaml
apiVersion: agents.grove/v1alpha1
kind: GroveAgentBackup
metadata:
  name: editor-nightly
spec:
  agentRef: editor
  schedule: "0 2 * * *"
  timezone: America/Los_Angeles
  consistencyPolicy: Live
  strategy:
    mode: Differential
    milestoneSchedule: "0 0 * * 0"
  destination:
    claimName: grove-backups
  retention:
    count: 14
```

To manage the schedule with Helm, put the same spec under
`backups.agentSchedules.editor-nightly` and omit `destination`. The chart
uses `backups.claimName`. Everyone listed in `backups.recipients` can decrypt
these archives. Limit Kubernetes writes to trusted administrators. Delegate selected agents through the [backup-manager role](access.md#agent-backup-management).

| Policy | What happens at the scheduled time |
| --- | --- |
| `Live` (default) | Copy immediately while the agent continues running. Files can reflect different instants. A file changing during the copy can produce an inconsistent archive. |
| `Defer` | Wait for an idle slot, then hold new launches during the copy. A persistent agent can defer indefinitely. |
| `Quiesce` | Hold new launches, let existing one-shot work finish and drain the resident through its normal retirement path. Demand can delay retirement. Release the hold after the Job finishes or fails. Normal scheduling resumes without changing the Agent spec. |

The operator pins the agent UID on first resolution. If the name is reused,
create a new schedule for the replacement. Check `status.agentUid`,
`status.phase`, `status.activeJob` and `status.lastSuccessfulBackup`.
The operator evaluates the five-field cron expression and creates an owned
Kubernetes Job for each due occurrence. Missed minutes during operator
downtime are skipped. One pending or running backup per schedule coalesces
overlapping ticks. Set `spec.suspended: true` to stop future backups.
A running Job has a one-hour deadline. If the schedule disappears, an
outstanding admission hold expires within 65 minutes.

Agent backups exclude the private audit directories. Restoring a backup
will not recover locally retained events, pending uploads or quarantined
files. Before retiring a home, check each tools server for pending batches
and verify delivery at the sink. With local-only recording, stop the server
and archive its audit files separately. Protect the remote audit store
under its own retention and recovery policy.

Only the selected home, working memory and local Git history are
mounted read-only. The worker needs sufficient local ephemeral space for
a plaintext tar archive. The encrypted payload is published as
`<schedule-uid>/snapshot-*/agent.tar.age` with a checksum manifest on the
same destination used for database backups. Retention applies separately
to each schedule UID.

### Choose the backup strategy

Omitting `strategy` selects `Full`. Each backup then stands alone. In
`Differential` mode, `schedule` determines when a Job runs and
`strategy.milestoneSchedule` sets a boundary in the same timezone
(default Sunday midnight). The first run and the first scheduled tick
after each boundary produce full milestones. There is no additional Job at
the boundary. A missed boundary forces a new milestone on the next run.

Between milestones, each archive stores files changed since the last
milestone, directory state for deletions, and the current agent definition.
GNU tar uses file timestamps and directory metadata. Changes to large files
can cause the entire file to be copied. Each differential reads the milestone
ciphertext to verify its checksum before reusing the index. Clock skew can
affect change detection. Use full backups if timestamps are unreliable.

`retention.count` counts restore points. A retained differential also keeps
its required milestone even when that milestone falls outside the count.
An archive with a `baseSnapshot` in its manifest depends on that sibling
directory. A manifest with no base identifies a standalone full archive.

Helm creates the `grove-backup-index` Secret. Only differential Jobs mount
it. It protects the filename index on the destination. An unreadable index,
a rotated key, changed recipients or a damaged base payload cause a fresh
milestone. The index and its key are unnecessary for recovery. Archive
encryption continues to use the deployment's approved age recipients.

### Inspect a recovered archive

Use GNU tar for milestones and differentials. Other readers can interpret
GNU incremental metadata as extra path components. Verify the encrypted
file's checksum against the manifest. In a private,
empty directory as an unprivileged user, decrypt and inspect the listing
before extracting. Treat agent-created files and symlinks as untrusted.

```sh
umask 077
age -d -i "$identity" -o agent.tar "$payload"
tar -tf agent.tar
mkdir recovered
tar --no-same-owner --no-same-permissions --listed-incremental=/dev/null -xf agent.tar -C recovered
```

For a differential, start by decrypting and extracting the full milestone
named by `baseSnapshot` using the commands above. Verify and decrypt the
chosen differential to a different tar file. Extract it into the same
isolated recovery directory using GNU tar with
`--listed-incremental=/dev/null` again. This can remove files inside that
directory. Skip all intervening differentials.

`agent.json` records the Agent spec, source identity, labels and backup
policy. The archive stores private files in `home/` and the working
memory tree in `memory/` alongside it.
`history/` holds local memory history. Check application databases and
Git history before using a live copy. This is an offline file recovery
workflow. Operator identities, messages, queued work, shared repositories,
external credentials and Gitea server state require separate recovery.

## Permanent retirement

Enable backups and configure the recovery recipients and destination before
retiring an agent. In Tree or Field, press Shift+R and confirm the agent name.
An operator with access to this agent can also use
`grove agent request '{"action":"retire","name":"example","uid":"AGENT_UID"}'`.
The root is protected. Acceptance sets `spec.retired` permanently. Applying
configuration that clears this flag fails CRD validation. Keep the retired
Agent object and its UID in the deployment.

Grove rejects new runs, drains active work, suspends schedules owned by
or targeting the agent, and moves direct children and owned schedules to
the nearest surviving ancestor. Descendants keep their own identities and
permissions. Retirement preserves the Agent and its history. There is no
resume or automatic restoration of children.

Inspect `status.phase`, `status.reason` and `status.retirement` on the Agent.
During `Retiring`, Grove creates a full encrypted archive in a separate
directory on the backup claim. The relative path is
`<archiveId>/snapshot-*/agent.tar.age`. The backup Job uses the configured
public recipients. The normal agent archive recovery instructions apply.
Scheduled retention cannot prune this directory. Keep the recovery key
outside the cluster.

Grove records Job completion after ciphertext readback, then releases only
the operator-created dedicated home PVC using UID and resource version
preconditions. The storage class controls reclamation. Registered volumes,
pool infrastructure and independent Git mirrors remain in place. A never-run
agent without a home finishes with `NeverProvisioned` and no archive.

A blocked or failed backup leaves the source in place and the agent retired
from service. Check the operator logs and the `retire-<archiveId>` Job.
An unconfirmed Job cannot authorize storage release. Once a failed or
unconfirmed Job expires, the controller can attempt the backup again.
`Retired` indicates that cleanup has completed.
