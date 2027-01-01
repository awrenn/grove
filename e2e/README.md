# Grove E2E · Codex agent with the multiplayer (MPAI) proxy

This Rust runner targets an **existing, isolated Grove deployment** with a Codex app-server and Grove's optional [codex-proxy sidecar](../codex-proxy/README.md). It drives the installed native Codex TUI and the Grove sidebar in separate pseudo-terminals. Both use Grove's normal Kubernetes connection setup. No agent is started by the runner.

| Group | One terminal | Two terminals in the same thread |
| --- | --- | --- |
| Direct | Codex, Grove | |
| Proxy | Codex, Grove | Codex + Codex, Grove + Grove, Codex + Grove, Grove + Codex |

Each case creates a fresh conversation. A second client joins by the full ID after the first reply, verifies the existing reply on screen, then alternates turns with the creator. Each participant sends a chat message and requests a harmless `printf` in the agent sandbox. The pair stays connected while the runner checks that peer input and replies appear live. Each reply has a unique marker absent from the prompt.

Use `all` only with a harness that accepts both routes on a single workload. The example harness requires a signed workload token on the multiplayer listener. Direct gateway connections do not carry that token.

The runner reads back the selected thread through each participant's route. It checks completed turns, exact input, a single authenticated sender prefix on each proxy message, unprefixed direct input, reply text, command execution, exit code and output. Command records establish execution on the targeted app-server. They do not prove VM isolation.

## Prepare a deployment

1. Use an idle test Agent with one running workload, a shell tool that can run `printf` without approval, retained thread history and no concurrent writers. Use your deployment's normal Grove workflow. Keep production data and credentials off this workload. Runs create durable history and may incur inference charges. A failed test may leave a turn running.
2. For direct cases, enroll a Grove device. For proxy cases, configure the `multiplayer` companion, two enrolled Grove users with participant bindings and an Agent signing registration, provider routes and two [Grove identity profiles](../agent-tui/README.md). Use different profile aliases, short-lived grant environment variables and authenticated usernames. This detects attribution using the local alias. Both profiles point at the same Agent UID. A single proxy case uses only the first profile. Direct cases allow an empty users array. With the example harness, create two idle test Agents and two configuration files. For direct cases select `services: [app]`, grant the test identity `grove/direct` on that Agent's labels, and set `users: []` in the runner configuration. For proxy cases select `services: [multiplayer]` on the other Agent. The proxy-only example keeps `app` private. Each test participant needs a `tokenEnv` entry in the CLI profile. Generate the matching service grant with that participant's enrolled identity using `grove token AGENT --service multiplayer`. The real Codex CLI and kubectl must be on PATH.
3. From this directory build both binaries and copy the example outside the checkout. Supply the context, namespace, exact agent name and UID, a client-selectable model and the expected upstream models. Relative paths use the runner's working directory. The example contains no secrets.

```sh
cargo build --locked --manifest-path ../agent-tui/Cargo.toml
cargo build --locked
cp deployment.example.json /tmp/grove-e2e.json
cp deployment.example.json /tmp/grove-direct.json
runner=target/debug/grove-codex-e2e
"$runner" list
```

## Run against the deployment

After editing the example, use the same filter with any mode. Choose `direct`, `proxy`, `all` or a case name printed by `list`.

```sh
"$runner" check /tmp/grove-direct.json direct
"$runner" check /tmp/grove-e2e.json proxy
"$runner" chat-only /tmp/grove-e2e.json proxy-codex-grove
"$runner" run /tmp/grove-direct.json direct
"$runner" run /tmp/grove-e2e.json proxy
```

- **check** authenticates and lists loaded thread IDs. When Grove is selected it also opens the empty sidebar composer. It sends no turns and does not start a native session.
- **chat-only** sends turns against the configured model. This checks actual client behavior and transcript contents. A model that ignores the requested format or shell command will fail the case. It cannot attest to the resolved credentials or upstream model.
- **run** requires the provider fixture below. It verifies the final model and Authorization header for every inference request, including the continuation after a shell command. A missing observation fails the case.

## Strict inference checks

Use a dedicated test provider route. The runner listens on `127.0.0.1:probe_port` for the duration of `run`. Configure a private TLS endpoint reachable from your test deployment that forwards POST requests ending in `/responses` to that listener, preserving the Authorization header and uncompressed JSON body. The runner does not publish a service or change the cluster router. The fixture implements streaming Responses with full input history, a deterministic reply and one shell function call for command turns. It does not forward requests to a model.

Configure the deployment's direct model route and each proxy user's external provider to reach that endpoint. Give each a **different synthetic** bearer key beginning with `e2e-` and at least 20 characters long. Load matching values into the runner environment using the example's `key_env` names. Keep these separate from Grove grants. For example, generate each test value once with `printf 'e2e-%s\n' "$(openssl rand -hex 24)"` and provision the same value on both ends through your test secret store. The fixture receives the test conversation and effective Authorization header. Never use a production key.

Choose a client model distinct from the deployment default so the direct case detects an ignored selection. Give Alice and Bob distinct upstream model IDs different from the client selection. A proxied turn must reach the fixture with its initiator's assigned model and key. This tests the configured router and credential injection path after the proxy. An upstream placeholder fails comparison.

## Local tests

`cargo test --locked` exercises the terminal driver, HTTP fixture, transcript assertions and matrix without touching Kubernetes. Live cases are opt-in and return a nonzero status on failure.

## Tools continuity

Use a disposable single-node k3d cluster with an empty Grove namespace and the
bundled OpenShell gateway. This test **restarts the operator**. Build
`docker build -f e2e/tools_restart.Dockerfile -t grove-probe:trial .`
from the repository root and import the image into k3d. Install Grove with
the following agent overrides, enroll the test administrator and run
`bash e2e/tools_restart.sh k3d-CLUSTER NAMESPACE` with that context selected.
Use Linux, jq, kubectl and the Grove CLI. Tear down the test cluster afterwards.

```yaml
agent:
  image: grove-probe:trial
  command: [/usr/local/bin/python3.14, -IB, /opt/grove/tools_restart.py]
  binaries: [/usr/local/bin/python3.14]
```

The probe uses the example harness launch protocol and opens a new HTTPS
connection for every MCP inventory request. It checks the agent and tools
pod identities and compares the sample timestamps with the operator Service's
readiness gap. Actions that require the operator API are outside this test.
