# Grove

Grove runs AI agents on Kubernetes. Give an agent a private home, a set of tools and a model. Run it once, put it on a schedule, or keep it available for chat. The agent keeps its identity and memory across runs.

**[Run your first agent](docs/quickstart.md)** · [Manage access](docs/access.md) · [Build a harness](docs/contracts.md) · [Contribute](CONTRIBUTING.md)

Grove is distributed as a [source-only alpha](docs/release.md). Start in a disposable cluster. The [Codex example](examples/codex/README.md) runs shell commands inside OpenShell without interactive approval. Treat access to its app server as shell access.

| Component | Responsibility |
|---|---|
| Operator | Reconciles Agent, [AgentRevision](docs/agent-revisions.md), AgentRun and AgentSchedule resources. |
| Grove CLI | Shows the agent tree and run history, manages agents and opens conversations. |
| OpenShell | Runs the agent and its tools in separate sandboxes and supplies configured credentials. |
| Gitea | Stores private Git mirrors of agent memory and history. |
| [Optional multiplayer proxy](codex-proxy/README.md) | Lets multiple Codex clients collaborate on an agent session. |

See [message paths](docs/flows.md) for delivery semantics and [reporting security issues](SECURITY.md) for private disclosure.

## Installation

See [pooled homes and the static launcher](docs/pooled-homes.md) for optional preallocated claims and the separate RBD chart.

Use one release per namespace. Install the Agent Sandbox CRDs and controller first. The cluster needs network policy enforcement, DNS, a storage class providing filesystem PVCs, and a node capable of running the configured workloads. Each agent and its tools share a dedicated ReadWriteOnce claim on their assigned node. The operator and mirror controller use a separate state claim. Use a trusted cluster network for internal HTTP to Gitea.

1. Build with `make images REGISTRY=registry.example.org/grove VERSION=0.1.0` and publish the desired images to a registry your cluster can read. Supply an agent image or build the [example Codex harness](examples/codex/README.md).
2. Copy [example.yaml](chart/example.yaml) into your deployment repo. Set node, workspace, image references, agent command and executable paths. Set storage.className if there is no default.
3. Set `openshell.enabled=true` for the bundled gateway and workspace initialization. For an existing gateway supply a dedicated workspace and its service, client TLS Secret and configuration ConfigMap in this namespace. See [deployment settings](docs/contracts.md#deployment-settings). OpenShell must allow Kubernetes driver configuration. The bundled chart manages its own mTLS credentials.
4. Install with Helm 3.19 and a values file. Confirm the cluster context first.

```sh
helm upgrade --install grove ./chart -n grove --create-namespace -f site.yaml --wait --timeout 10m
make install
```

Grove uses the Kubernetes API group `agents.grove`. The optional multiplayer plugin uses `codex-proxy.grove`. Agent UIDs, ownership, run history and storage bindings depend on resource identity.

Configure [custom capabilities and profiles](docs/contracts.md) in the deployment values. Keep provider assignments, real workloads and credentials outside this repository.

Helm installs missing CRDs on first install. Apply reviewed changes in chart/crds before upgrades. Keep the operator SQLite volume, homes, history, Gitea data and credentials together when restoring.

The operator, tools and optional proxy build for Linux amd64 and arm64. Use Docker BuildKit and set `DOCKER_DEFAULT_PLATFORM=linux/arm64` to build for ARM on an amd64 host. The final Debian package installation requires native or emulated target execution. Changing the agent image or command drains and replaces persistent runs. One-shot runs finish on their original image.

Companions have restricted egress. For Kubernetes API clients, configure the [API addresses for your cluster](docs/contracts.md#companions) and the plugin's RBAC.

## Optional workload authentication

For each AgentRun, Grove gives the agent sandbox, tools sandbox, and every companion pod a shared public verification key and a distinct signed identity token. The private signing key stays with the operator.

Authors can use these [workload identities](docs/contracts.md#workload-identity) to authenticate connections between members of the run. Each application decides whether to require a token and which callers to accept. Shared clients such as Messenger are outside the run.

Grove also provides [agent identity and external service tokens](docs/federation.md). Administrators grant access per Agent UID, member, audience and scope.

## Workload isolation

Grove installs without a VM runtime. To enable isolated workloads, install the handler on the workload nodes, register its Kubernetes RuntimeClass and allow OpenShell to attach it. For example, a deployment with Kata can use these Helm values.

```yaml
isolation:
  secureRuntimeClass: kata-qemu-runtime-rs
  defaultSecure: true
```

Set `defaultSecure: false` for opt-in isolation. Each Agent can override the release default with `spec.secure`. The runtime applies only to the agent and tools sandboxes. Companion pods use the cluster default. See [agent isolation](agent-operator/README.md#agent-isolation) for admission behavior.

## Credentials

| Account | Default Secret | Existing Secret switch | Keys |
|---|---|---|---|
| First Grove administrator | grove-bootstrap | bootstrap.useExistingSecret | token (at least 32 characters) |
| Bundled Gitea administrator | grove-gitea-admin | gitea.admin.useExistingSecret | username, password |
| Optional memory reader | grove-memory-reader | gitea.reader.useExistingSecret | username, password |
| Archive writer | memory-archive-writer | gitea.useExistingSecret | username, password |

Each switch is independent. Set the corresponding `secret` field to override a name. If an external secret manager supplies the credentials, sync the named Secrets before installation. Set the usernames in gitea.admin.username and gitea.writer to match. Use raw values without trailing newlines. The [existing Secrets example](existing-secrets.yaml) contains no credentials.

See [memory storage](docs/repository-routing.md) for local private history and private Gitea mirrors.

See [operator and agent backups](docs/backups.md) for encrypted snapshots, scheduling and recovery checks.

Bundled Gitea creates missing accounts in a post-install and post-upgrade Job and verifies credentials and roles. Existing passwords are never reset. Rotate them in Gitea and update the Secrets together. External Gitea requires gitea.host, gitea.port and a pre-created writer with repository creation rights. Set gitea.enabled=false and gitea.useExistingSecret=true. No admin access is needed for external Gitea.

Generated Secret values are visible to readers of Helm release records. Restrict that access. Use Helm connected to the cluster for upgrades so lookup can preserve generated credentials. Offline rendering generates fresh values.

For the first Grove account, run locally with the intended Kubernetes context and namespace. The client generates its own key. Substitute the configured Secret name if necessary.

```sh
GROVE_BOOTSTRAP_SECRET="$(kubectl -n grove get secret grove-bootstrap -o jsonpath='{.data.token}' | base64 -d)" grove identity init --username administrator
```

The operator records first enrollment once in SQLite. Further users require approval. Direct app-server access requires a matching service role and an application listener. Enable `allowWorkspaceAccess` to expose application ports. See [deployment settings](docs/contracts.md#deployment-settings).

For clients without Kubernetes credentials, configure [network access](docs/wake-gateway.md#network-clients) and follow [device enrollment](agent-tui/README.md#connect-without-kubernetes).

See [human sign-in methods](docs/human-login.md), [roles and scoped access](docs/access.md), [platform enrollment](agent-tui/README.md#provision-a-trusted-grove-user) and [multiplayer invitations](codex-proxy/README.md#grove-cli-invitations).

## Verification

Run `make test` with the [local check prerequisites](CONTRIBUTING.md#local-checks). Run `make check-package` to render the packaged standalone example offline. Run `make verify` for the Verus models. [Operator notes](agent-operator/README.md) describe proof boundaries. The adapters, filesystem, Git transport, external services and HTTP implementation require integration testing.

See the [Codex and Grove terminal test matrix](e2e/README.md) for direct and multiplayer deployment checks.

## License

Grove is licensed under the [MIT License](LICENSE). The bundled OpenShell chart retains its [own license](chart/licenses/README.md).

## Wake on connection

The optional [wake gateway](docs/wake-gateway.md) accepts authenticated TLS streams for enabled Agents and holds interactive OpenShell runs while clients are connected. Its external listener also serves [public onboarding skills and optional CLI downloads](docs/wake-gateway.md#public-onboarding).
