# Codex harness

This optional agent image runs one Codex app-server per Grove sandbox. It supports one-shot tasks and persistent inbox deliveries. It uses the [Grove workload protocol](../../docs/contracts.md) and discovers the paired tools through MCP. No multiplayer plugin is required.

## Local parallelism

The harness enables Codex `multi_agent`. Codex can split work across helper threads inside the same app server. They share the Grove Agent identity, AgentRun, sandbox resources, workspace and credentials. Coordinate writes to shared files. Helper threads can make concurrent inference requests, and the harness imposes no aggregate token or cost limit.

For scheduled work, helpers inherit the thread's MCP selection and run headers. These are context hints within the same security boundary. The harness counts helper activity toward persistent Busy status. Only the submitting turn supplies the Grove answer and required tool receipts. Have that turn make any calls listed in `requiredCalls`.

Use Grove's `agents.spawn` for work that needs an independent identity, narrower permissions or a separate sandbox.

## Mailbox conversations

The harness maps the authenticated sender and opaque Grove conversation key to a Codex thread in `$CODEX_HOME/grove-conversations.sqlite`. Keep this database with the agent’s private Codex sessions when backing up or restoring its home. A fresh key starts a new thread. Follow-ups steer an active turn or resume the saved thread, including after a restart. Direct app-server clients manage their own threads.

## Scheduled threads

Every schedule tick starts a fresh ephemeral Codex thread. When a compatible chat runtime is awake, the same app server runs the task alongside chat. Each thread gets its own MCP selection, prompt, tool evidence and result. Cancellation targets the scheduled turn, and the harness unsubscribes after completion. Threads share the agent home and memory. Save anything needed for the next tick in memory.

## Try it

From the repository root, build for your worker architecture and run the offline adapter tests.

```sh
docker build -f examples/codex/Containerfile -t registry.example.org/grove/codex:0.1.0 examples/codex
docker run --rm --network none -v "$PWD/examples/codex:/tests:ro" -w /tests \
  --entrypoint python registry.example.org/grove/codex:0.1.0 -B -m unittest -v
```

The image test in `test_scheduled_threads.py` keeps chat active while schedules call different tools and spawn local helpers. It checks the helper model, MCP selection, run headers, result isolation and required-call handling. It uses the packaged Codex app server with local Responses and MCP fixtures. The test skips outside the image when `/opt/grove/codex` is absent.

Run the matching queue and MCP dispatch tests from the repository root.

```sh
cargo test --locked --manifest-path agent-operator/controller/Cargo.toml overlapping_schedule_ticks
cargo test --locked --manifest-path tools/Cargo.toml shared_mcp_server_keeps_scheduled_catalogs
```

Replace the registry with yours and publish the image. Copy [values.yaml](values.yaml) to codex.yaml. Set the image, default model and Responses API base URL. Match the host, port and path in the OpenShell network policy to your endpoint. The example uses an internal service without an API key. For a key-backed endpoint, configure an [OpenShell provider](../../docs/contracts.md#inference) and remove the example's unauthenticated network rule. The harness sets Codex's `env_key` to the variable name after checking the placeholder. Set `spec.runtime.inference.model` on an Agent to override the deployment model.

Follow the [installation guide](../../README.md) with your site values and apply the Codex overlay last. To check the combined configuration before installing, run

```sh
helm template grove ./chart -n grove -f site.yaml -f codex.yaml --api-versions agents.x-k8s.io/v1beta1
```

Use a dedicated home for each agent. The harness regenerates its Codex config on launch. Codex runs shell commands without interactive approval inside OpenShell. Treat access to the app-server as shell access. Without a service port it listens on a private Unix socket. With `services.app.port` configured and selected, it listens on the assigned loopback port through OpenShell. When the multiplayer companion is present the listener verifies the signed workload identity of that companion.

For persistent agents, use `services.app.readiness: reported` in the [agent service definition](../../docs/wake-gateway.md#agent-hosted-endpoints) to delay connections until the local Codex client completes initialization. The harness reports a full runtime snapshot on initialization, every activity transition and every 60 seconds. Only requested services appear in the ready list. The private companion listener starts before this report.

One-shot tasks report the answer and failure type before exiting. Required calls support server.tool names and alternatives separated by `|`. The example rejects diagnostic and argument-specific requirements before starting a turn. A receipt confirms the harness report. Verify external effects separately.
