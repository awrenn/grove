# Codex Proxy architecture decision

Grove authenticates human devices and owns role bindings. The plugin defines its participant role, validates signed grants and owns its workload signing registrations. The [deployment guide](README.md) describes enrollment.

## Ownership

| Component | Responsibility |
| --- | --- |
| Codex Proxy | Own the application directory, Rust and Verus code, dependency lockfile, build context, binary, container image, releases, installation manifests, CRDs and RBAC. Use the name `codex-proxy` for the directory, binary and image. |
| Grove operator | Launch and clean up generic workload companions. Supply the connection to the designated agent’s existing app-server and explicitly requested resources. Keep the companion API independent of application protocols, user schemas and inference providers. |
| OpenShell | Isolate the agent and its app-server. Resolve provider credentials for authorized inference requests. |

The proxy runs in its own container outside the agent sandbox. The proxy verifies the dedicated supervisor’s WebSocket endpoint with the application CA. It receives no gateway credentials. Attaching a companion grants effective shell authority over its target. Only an administrator may authorize attachment. An unrelated companion, such as a thread kicker, must work through the same interface without a Grove code change.

## User configuration

1. Administrators assign Grove users and groups the role `codex-proxy.grove/participant` using Agent label selectors. Provider assignments are public role metadata.
2. The proxy installation supplies the CodexAccess CRD and RBAC. Each CodexAccess binds an Agent UID to its public inference signing key. Keep the private key in a Secret.
3. The proxy checks the run-scoped human signature, audience and target and watches grant revisions and its own registration through Kubernetes. It denies access on watch loss. Clients use standard WebSocket bearer authentication.

## Session behavior

- Support native Codex TUI and desktop clients against one unmodified app-server. The proxy authenticates participants and attributes their messages. Codex has one upstream login.
- Every authorized participant may create threads and start turns on a shared thread. There is no viewer role.
- The turn initiator determines the inference identity for the entire turn, including tool continuations. A new turn on the same thread uses its own initiator’s identity. Keep provider credentials outside the agent.

## Acceptance checks

- Install the proxy package against a cluster with Grove already installed. Verify that the package creates its own CRD and RBAC and that Grove can run unrelated companions without the proxy installed.
- Use the Kubernetes API to enroll Alice and Bob for one test agent. Verify that both can create threads through the same proxy. Verify that a user without access to that agent cannot list or create threads through that same endpoint.
- Revoke Bob through the custom resource. Verify that his connected client loses access, reconnection fails and Alice can continue without a proxy restart.
- Have Alice complete a turn and Bob start the next turn on that same thread. Verify both clients see the same history with one authenticated sender prefix per message. Check the selected provider identity on each request. Distinguish placeholder selection from actual upstream credential substitution.
