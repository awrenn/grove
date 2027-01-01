# Pooled homes and the static launcher

Experimental, for a new installation in an operator-controlled workspace. Default installations continue using one home PVC per agent. Pooled homes work with a dedicated RWO filesystem StorageClass. Ceph is optional.

```yaml
storage:
  mode: pooled
  shards:
    className: grove-ceph-rbd
    size: 100Gi
    count: 1
    maxAgents: 1
    bootstrap: true
```

Use the built-in controller with dynamic homes. Start with a fresh workspace and provider profiles. Helm installs the GroveHome CRD on a fresh install. Apply the matching CRDs separately for upgrades. Keep placement settings stable across revisions. Each shard worker runs on the configured Grove node. More shards increase capacity on that node. Operator state uses a separate claim.

## Optional RBD storage

The separate `grove-storage` chart targets an existing Rook cluster. Render it for the Ceph namespace, for example with `helm template grove-storage grove-storage -n rook-ceph`. Check the provisioner, CSI Secret names and host failure domains against your installation. The chart supplies a retained block pool and ext4 StorageClass. Defaults use three host replicas and require two for writes. Use independent physical hosts to tolerate host loss. Replication also replicates accidental deletes. Back up the databases, home volumes and metadata separately.

## Ownership and isolation

The controller fills shards in order. A database reservation pins the agent, slot, PVC UID and GroveHome UID. The last slot lookup uses the shard index. An existing reservation takes a keyed read. Finding free space takes at most one lookup per configured shard. Reservations survive retirement and have no automatic recycling. Each shard holds exactly one agent. Increase the claim count to add capacity.

The worker watches its shard, prepares UID directories and records readiness. Only the worker gets the full volume. Agents mount their private directory at /sandbox/data and their memory subtree read-only at /sandbox/data/memory. Tool containers receive their designated directories. Restrict raw sandbox creation, PVC mounting, pod creation and GroveHome writes to trusted administrators and controllers. Anyone who can supply arbitrary driver configuration for the workspace could mount an entire shard.

ReadWriteOnce permits multiple pods on one node. Do not start a replacement writer on another node until the original writer has stopped, the old node is fenced and the volume is detached. Automatic failover and shard relocation are outside this implementation.

## Filesystem enforcement

All pooled launches require stock OpenShell Landlock with hard_requirement and include_workdir disabled. The controller checks the gateway-reported filesystem policy before binding the workload and admitting tools. A missing policy, workdir grant, weaker compatibility mode or unexpected path list blocks admission. The same requirement applies to older captured pooled revisions when starting new workloads. Dedicated-volume behavior is unchanged.

The Kubernetes pod must run the agent as UID and GID 10001, drop all capabilities and disable privilege escalation. The controller checks the volume subpaths even with bootstrap disabled. Do not mount the shard root in a sandbox. Stock OpenShell fixes the UID and GID before warm assignment. These identity checks protect against privilege drift but provide no separation between two agents sharing the same UID. Give each agent separate subpath mounts.

## Launcher handoff

Set bootstrap to false to keep normal agent startup. With bootstrap enabled the operator image includes a static musl executable, staged atomically by the worker. The controller mounts that file read-only at /opt/grove-init. The agent image needs no shell or installer. Configure an absolute executable in agent.command and allow the original executable in agent.binaries. The launcher receives access to the runtime endpoint only. Existing profiles with different binary lists fail the startup drift check.

The launcher sends the public agent, run and attempt IDs to the runtime endpoint via the run provider. The operator checks the live sandbox, process, running pod, declared subpaths and pinned storage identities before binding. Pending responses retry for up to 45 seconds. A matching handoff supplies workload identity and typed settings. The launcher carries forward PATH and the configured inference variable, rebuilds the Grove environment and calls exec with the original arguments. Images requiring additional environment variables need compatibility testing. The application must still claim launch. Tools use their existing startup path.

Run `make test-bootstrap` with Rust 1.100, both Linux musl targets, readelf, file and support for executing both architectures. The launcher verifies its effective UID and GID, sets and confirms no_new_privs and marks descriptors above stderr close-on-exec. The Verus admission predicate requires these results and matching nonzero agent, run and attempt IDs and member. The proof trusts the adapter results. HTTP, parsing, the operating system, OpenShell enforcement and mount handling are outside the proof. Run the launcher tests as a nonroot user with a nonzero primary group.

## Warm starts

This integration uses normal sandbox creation. The launcher separates identity delivery from container creation. It cannot change the mounts of a pre-existing pod. Warm attachment would require per-claim attachment, guest verification, exclusive writer fencing and reliable detach on deletion.

### Disposable two-agent probe

Use a fresh namespace and dedicated gateway with the test operator image. The [probe overlay](../e2e/pooled-values.yaml) is specific to a cluster with local-path storage. It uses CPython 3.14 with SQLite and expects a Linux mount table. Supply an unmodified image containing /usr/local/bin/python3.14. Configure the same node for Grove, OpenShell and the sandbox node selector. The overlay replaces the agent command for every agent in the release. Keep it away from existing workspaces.

Render from the repository root with a deployment file containing the test node and image references. Check that the rendered command includes the script.

```sh
helm template grove chart --namespace grove-pooled-test \
  --api-versions agents.x-k8s.io/v1beta1 \
  -f test-images.yaml -f e2e/pooled-values.yaml \
  --set-file 'agent.command[3]=e2e/pooled_probe.py'
```

After installing in the isolated namespace, start two fresh Persistent agents. The probe claims launch, compares its environment with the returned identity, requires a read-only memory mount, and commits one row per run. It logs the agent and run UIDs, start count and WAL size, then stays alive for 15 minutes. Expect both counts to start at one. Suspend one agent, wait for its sandbox to retire, then resume it. Its next log should show two starts, a new run UID and the same agent UID. Verify the other agent retains its original run and pod UID. Confirm distinct GroveHome UIDs on distinct shards. Retire both agents before tearing down the test release. Helm keeps the shard claim, so track it during disposable namespace cleanup.

The local regression test uses temporary SQLite files and simulated mount flags. Run it with `python3 -B -m unittest discover -s tests -p test_pooled_probe.py`.

Before enabling pooled homes on a runtime, run the [isolation probe](../e2e/pooled_probe.py) with two agents. Verify UID and GID 10001, no_new_privs, zero effective capabilities and denial of a directory listing on `/sandbox`. Restart one agent and repeat the checks on both.
