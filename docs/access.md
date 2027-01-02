# Human access

A Grove account can use [certificates, SSH keys, API keys and OIDC](human-login.md). Kubernetes administrators manage grants through namespaced GroveGroup and GroveRoleBinding resources. The operator checks current subjects and Agent labels when a user requests access. One person can have different roles for different sets of Agents.

The operator watches both resource types and indexes group membership and direct and inherited grants. Each access check reads the device and account from SQLite and follows only the caller's memberships and matching subject entries. A binding counts once. If multiple subjects match, the first one determines which group revision, if any, appears in a service token.

Startup and watch recovery list resources in pages of up to 500. Grant checks fail closed until both indexes are ready. After a watch error the operator discards the affected index and requires a fresh list. Permission changes can take effect with watch delivery lag. The gateway still checks the named grant revisions when admitting a connection.

```yaml
apiVersion: agents.grove/v1alpha1
kind: GroveGroup
metadata: {name: developers}
spec:
  users: [alice, bob]
---
apiVersion: agents.grove/v1alpha1
kind: GroveRoleBinding
metadata: {name: development-operators}
spec:
  subjects: [{group: developers}]
  role: operator
  selector:
    matchLabels: {team: development}
---
apiVersion: agents.grove/v1alpha1
kind: GroveRoleBinding
metadata: {name: design-chat}
spec:
  subjects: [{user: alice}]
  role: user
  selector:
    matchLabels: {team: design}
```

Each subject names one user or group. Use bare account names. Any listed subject can match. All label pairs must match the Agent CR. Set `matchLabels: {}` explicitly for every Agent in the namespace. Matching grants are additive. An [individual child grant](#individual-child-grants) can also authorize access. Treat permission to update groups, bindings or Agent labels as authorization administration.

| Role | Effect |
| --- | --- |
| admin | Global user administration, agent management and interaction. Requires an empty selector. The bootstrap administrator also has these rights. |
| operator | Interact with matched Agents, manage their instructions and lifecycle, start runs and manage schedules. Only admins can manage the root. |
| backup-manager | Resolve a matched Agent by name and manage its backup schedules. Only admins can manage backups for the root. |
| user | Read and send mailbox messages for matched Agents, including wake on message. |
| domain/role | Discover matched Agents and request signed service grants. The application decides what the role and metadata mean. |

Agent service grants are independent of workspace membership. Even platform administrators need a matching service role. The operator manages OpenShell with its own infrastructure credentials.

## Individual child grants

An agent with delegation authority can grant a human access to a newly created child through [`agents.create_agent`](../agent-operator/README.md#named-children-and-forwarding). The controller takes the account from an authenticated incoming human message or its recorded forward. The account must be active. The grant is stored on that child at creation. Role `user` allows mailbox access. Role `operator` includes user access, lifecycle management, instruction edits, runs and schedules. Omitting `access` adds no individual grant. Existing matching bindings remain effective in all three cases.

The controller stores the account as `human:<username>` in `agents.grove/child-user` or `agents.grove/child-operator`. Remove the corresponding annotation to revoke the individual grant. Treat write access to these annotations as authorization administration. The grant applies only to this child and conveys no service, root, direct creation or account administration privileges. The account still needs an active enrolled device. Human access to a parent is independent.

## Kubernetes transport

The [CLI enrollment workflow](../agent-tui/README.md#provision-a-trusted-grove-user) grants EndpointSlice discovery and pod port-forwarding. These permissions span the namespace. The operator's event stream exposes activity metadata to port-forward clients. Only grant transport to people trusted with network access to the namespace. Keep unrelated sensitive services elsewhere. A kubeconfig with independent permissions can bypass Grove's application checks. Audit existing Kubernetes grants before onboarding restricted users.

## Agent API

Run `grove -n grove agent request '{"action":"fleet"}'` with an enrolled device to retrieve the authorized fleet. The interactive TUI uses the [authenticated fleet stream](../agent-operator/README.md#authorized-fleet-view) and requests archived runs by cursor. Use `grove -n grove agent request '{"action":"resolve","name":"review"}'` for a single visible agent's UID. Without an enrolled device the read-only viewer uses the caller's own kubectl credentials.

Use a name and the immutable UID from the fleet or a targeted lookup for each existing target. Grove constructs the Kubernetes writes. A caller cannot pass through arbitrary manifests, change a target's labels, set a companion, mount a Secret or substitute a different invocation target.

```sh
grove -n grove agent request '{"action":"create","name":"review","labels":{"team":"development"},"instructions":"Review changes"}'
grove -n grove agent request '{"action":"run","name":"review","uid":"AGENT_UID","task":"Review the latest changes"}'
grove -n grove agent request '{"action":"runStatus","name":"review","uid":"AGENT_UID","runName":"RUN_NAME","runUid":"RUN_UID"}'
grove -n grove agent request '{"action":"schedule","name":"review","uid":"AGENT_UID","task":"Review changes","cron":"0 9 * * 1","timezone":"UTC"}'
```

Use the name and UID from the `run` response for `RUN_NAME` and `RUN_UID`. Keep the original agent UID. The operator checks current permissions and both identities on each `runStatus` request. While the run record exists, the response includes `phase`, `terminal` and the final `result` when available. A null result does not indicate success.

Creation uses the deployment defaults with no additional profiles or capabilities. Existing Agent actions include `suspend`, `force-suspend`, `resume`, `instructions` (add the instructions field) and `delete`. For `pauseSchedule`, `resumeSchedule` and `unschedule`, also pass the schedule resource name as `schedule`. A binding change controls subsequent requests. It does not cancel accepted work.

An operator can run `grove -n grove agent request '{"action":"force-suspend","name":"review","uid":"AGENT_UID"}'` to block admissions and stop active work even with live demand or a busy inbox. It sets `spec.suspended` and the `agents.grove/force-suspend` annotation together. Ordinary suspension allows work to drain. Forced suspension uses the controller's failed-run cleanup path, retaining run history. A lost workload still requires confirmation. The command acknowledges the patch. Wait for cleanup before resuming, since reconciliation and upstream socket closure are asynchronous. Use the `resume` action to clear both fields.

## Agent backup management

Grant `backup-manager` to a user or group with a selector on **Agent labels**.
Existing operator, user and child grants do not include this permission.
An admin can manage all agent backup schedules. Enable backups in the
deployment before using these actions.

```yaml
apiVersion: agents.grove/v1alpha1
kind: GroveRoleBinding
metadata: {name: design-backups}
spec:
  subjects: [{user: alice}]
  role: backup-manager
  selector:
    matchLabels: {team: design}
```

Use the existing authenticated agent API. Resolve the name and supply the
returned UID on every management request.

```sh
grove agent request '{"action":"resolve","name":"editor"}'
grove agent request '{"action":"getBackup","name":"editor","uid":"AGENT_UID"}'
grove agent request '{"action":"createBackup","name":"editor","uid":"AGENT_UID","settings":{"schedule":"0 2 * * *","timezone":"Etc/UTC","retention":{"count":14}}}'
grove agent request '{"action":"updateBackup","name":"editor","uid":"AGENT_UID","settings":{"strategy":{"mode":"Differential","milestoneSchedule":"0 0 * * 0"}}}'
grove agent request '{"action":"pauseBackup","name":"editor","uid":"AGENT_UID"}'
grove agent request '{"action":"resumeBackup","name":"editor","uid":"AGENT_UID"}'
grove agent request '{"action":"deleteBackup","name":"editor","uid":"AGENT_UID"}'
```

Create uses the Agent name as the schedule name and pins its UID. For an
existing schedule with a different name, pass its resource name as
`backup`. A schedule must already be bound to the selected UID. Partial
updates accept `schedule`, `timezone`, `retention.count`, `strategy.mode`,
`strategy.milestoneSchedule`, `consistencyPolicy` and `suspended`.

This permission can affect availability through `Quiesce` and can reduce
retention on the next successful backup. Pause and wait for active work
to finish before deleting a schedule. Deleting a schedule leaves its
archives in place. Coordinate changes to Helm-managed schedules with the
deployment owner, since a release can recreate them or change settings.

The deployment controls the destination and encryption recipients.
The role alone grants no mailbox, shell, archive download, restore or
operator database backup access. See [backup policies](backups.md).

## Application grants

The enrolled device calls the agent API with action `token`, name, uid and service. The operator resolves the required role from the catalog and checks exactly one binding. The operator publishes service keys and token revocations in the Agent's UID-named `AgentTrust`. Verify the EdDSA signature with the expected agent's public key, type `grove-agent+jwt`, issuer `grove`, audience `grove-agent`, agent_uid, service, subject, issuance and expiration. Check the token ID against revocations. The signed grant contains the role, binding, group and account revisions, and public metadata. The gateway enforces grants and keys at admission. Administrators can disconnect existing streams by user. See [issuance and revocation](wake-gateway.md).

## Sandbox resources

Select an agent and press **u** in the TUI or open **Resources** in the web app.
Use Tab to move between fields, **d** to inherit deployment defaults, and Enter to save.
In the browser choose Defaults and Save to restore inheritance. Only a human with
operator access to that agent can edit resources. The root requires admin access.
Agent tools cannot change these settings. New runs use the updated revision.
An active sandbox keeps its original allocation.

The deployment sets `sandboxResources.defaults`, `sandboxResources.maximum` and
`sandboxResources.sharedGpu` in Helm. Apply the updated Agent CRD before upgrading
the controller. The chart preserves a 2000m CPU / 4096 MiB agent and 1000m CPU /
1024 MiB per tools sandbox. Each sandbox has a default ceiling of 2000m and
4096 MiB. Raise the ceiling in Helm for larger workloads. Requests equal limits.
Kubernetes adds RuntimeClass overhead per secure pod.

An Agent can override the defaults with one complete allocation. Omit
`spec.resources` to follow future default changes.

```yaml
spec:
  resources:
    agent: {cpuMillis: 750, memoryMiB: 2048}
    tools: {cpuMillis: 250, memoryMiB: 512}
    gpu: false
```

The human API actions take the Agent name and UID. Read `resources` first.
Send `setResources` with `previous` set to the returned allocation (null when
inherited) and `resources` set to the desired allocation or null. Check for
`saved: true`. A `problem` response means the change was rejected.

A GPU-enabled deployment must provide the OpenShell-approved `grove-nvidia`
RuntimeClass and a working time-sliced `nvidia.com/gpu` device plugin.
The node must carry `agents.grove/gpu-mode=time-slicing` only while serving
that configuration. Enable `sandboxResources.sharedGpu` only after validating the GPU claim path.
The operator requests one time slice for the standard agent sandbox only.
Tools remain CPU-only. Secure agents reject GPU allocation. The editor never
changes isolation. Time slicing does not isolate GPU memory or faults.
