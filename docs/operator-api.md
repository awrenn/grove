# Grove operator API and test map

This inventory covers the operator's externally dispatched operations and resources. The harness, MCP extensions and multiplayer proxy have their own protocols. The tables group operations by the state they change. Each proof covers the indicated decision with supplied inputs. Parsing, requests to Kubernetes, durable writes and delivery of effects still need integration tests.

## Agent and runtime operations

[Agent calls](../agent-operator/controller/src/api.rs) use `POST /v1/call` with JSON field `action`. The tools client presents a run credential. The permissions response, per-run selection and implementation of each action all contribute to the usable tool set. [Runtime calls](../agent-operator/controller/src/artifacts.rs) use `POST /v1/runtime` with `op` and a separate runtime credential.

| Surface | Operations | Decision or contract | Functional checks |
| --- | --- | --- | --- |
| Tools startup | `permissions`, `seed`, `seed_applied` | [Tool selection](../agent-operator/src/tools.rs), bootstrap state | Run selection and seed delivery |
| Agent observation | `get_self`, `get_run`, `run_status`, `find_ancestor`, `list_agents`, `list_runs` | [Live grants](access.md), owner and run bindings | Keyed lookups, replacement, scoped pages |
| Agent management | `create_agent`, `spawn`, `invoke`, `modify_agent`, `delete_agent`, `revoke`, `restore`, `cancel_run` | [Delegation](../agent-operator/src/authority.rs), [child admission](../agent-operator/src/queue.rs), [lifecycle](../agent-operator/src/lifecycle.rs) | Concurrent child reservations, ambiguous creates, cancellation and drift |
| Schedules | `schedule`, `schedule_self`, `list_schedules`, `modify_schedule`, `delete_schedule` | Owner, target UID and schedule state | Self binding, tick materialization, shared target, schedule replacement |
| Mail | `send_message` including forward, `reply`, `list_unread`, `list_messages`, `search_messages`, `list_threads`, `read_message`, `read_thread` | [Reply permission](../agent-operator/src/mailbox.rs), [SQLite receipts](../agent-operator/src/store.rs) | Generated mailbox traces, wake coalescing, persistent delivery |
| Directory and memory | `directory_publish`, `directory_remove`, `directory_read`, `directory_list`, `directory_search`, `directory_history`, `read_agent_memory` | [Repository routing](repository-routing.md), revision checks | Concurrent writes, history pages, missing archives |
| Appearance | `render_avatar`, `update_avatar`, `pin_doodle` | [Styles](../agent-operator/src/looks.rs), [bitmap validation](../agent-operator/src/doodle.rs) | Preview versus write, self scope, bounded drawings |
| Runtime | `launch`, `status`, `events`, `claim`, `accept`, `result` | [Status observations](../agent-operator/src/status.rs), [delivery transitions](../agent-operator/src/identity.rs) | Startup, readiness, handoff restart and conflicting receipts |
| Both endpoints | `identity`, `exchange` | [Workload federation](federation.md) | Issuance and exchange fixtures in [sts](../agent-operator/controller/src/sts.rs) |

## Human clients and gateway

[Transport](../agent-operator/src/transport.rs) separates device, enrollment, fleet, session fleet and service streams. The [control RPC](../agent-operator/controller/src/human.rs) uses length-prefixed JSON. An `identity` value selects an operation. Requests with `identity=agent` also supply `action`. Conversation requests use fields directly.

| Surface | Operations | Evidence and scope |
| --- | --- | --- |
| Device and account | `init`, `collect`, `status`, `pending`, `requests`, `approve`, `reject`, `devices`, `renew`, `revoke`, `list`, `history`, `audit`, `disconnect`, `suspend`, `resume` | [Accounts](../agent-operator/controller/src/human/accounts.rs), enrollment and suspension tests |
| Login | `challenge-ssh`, `challenge-oidc`, `login-certificate`, `login-api`, `login-ssh`, `login-oidc`, `request-api`, `link-oidc` | [Login flow](human-login.md), CLI enrollment fixture and optional Keycloak test |
| Credentials | `credential-list`, `credential-pending`, `credential-approve`, `credential-reject`, `credential-add`, `credential-replace`, `credential-revoke` | [Root decisions](../agent-operator/src/identity.rs), replacement and account revision tests |
| Agent actions | `fleet`, `history`, `resolve`, `create`, `instructions`, [`resources`, `setResources`](access.md#sandbox-resources), `suspend`, `force-suspend`, `resume`, [`retire`](backups.md#permanent-retirement), `delete`, `run`, `runStatus`, `schedule`, `unschedule`, `pauseSchedule`, `resumeSchedule` | [Access handler](../agent-operator/controller/src/human/access.rs), role and owner tests |
| Service and key actions | `token`, `rotate-key`, `revoke-key`, `revoke-token`, `rotate-identity-key`, `revoke-identity-key`, `rotate-federation-key`, `revoke-federation-key` | Service grants inherit verified session expiry. Device-only requests use 24 hours. [Gateway](wake-gateway.md) checks admission. |
| Conversation | Read since cursor, send body, reset main thread | Current UID, cutoff and receipts determine the result. See [human dispatch](../agent-operator/controller/src/human.rs). |

## Resources and streams

* [Namespaced CRDs](../agent-operator/deploy/crds.yaml) use `agents.grove/v1alpha1`. Agent, AgentRevision, AgentRun and AgentSchedule define desired work. GroveGroup and GroveRoleBinding describe access. AgentTrust publishes service verification state. WakeDemand records demand. Compare the [Rust types](../agent-operator/controller/src/resources.rs), generated CRDs and rendered chart together.
* [Coordination](../agent-operator/src/coordination.rs) models demand, routing and progress under stated assumptions. [Pair decisions](../agent-operator/src/pair.rs) cover sandbox ownership. [Watch recovery](../agent-operator/controller/src/watch.rs) and [scoped tests](../agent-operator/controller/src/tests/scoped.rs) check the controller adapters.
* Read endpoints include `/health`, `/metrics`, `/v1/events` and `/v1/fleet` on their respective listeners. [Event filtering](../agent-operator/src/events.rs) covers committed message, spawn, start and finish facts. Prometheus metrics have separate scrape tests.
* [Issuer](../agent-operator/controller/src/human/issuer.rs) exposes `/.well-known/openid-configuration`, `/jwks` and `/agents/{uid}/jwks`. [Federation](../agent-operator/controller/src/sts.rs) also serves discovery and JWKS under `/federation` and `/identities/{uid}`.

## Running generated scenarios

Run from the repository root. These tests use a temporary directory, an in-memory Kubernetes API and SQLite. They require no cluster, model, credentials or external services.

```sh
PROPTEST_CASES=32 PROPTEST_RNG_SEED=42 cargo test --locked --manifest-path agent-operator/controller/Cargo.toml tests::model
```

Each generated suite runs 32 cases by default. Omit the seed for fresh cases. To replay, use the same seed, generator and locked dependencies. Proptest shrinks failing inputs and records regression seeds under `agent-operator/controller/proptest-regressions`. Keep the minimized operation sequence as a named test once the expected behavior is established.

[Generated tests](../agent-operator/controller/src/tests/model.rs) cover two boundaries.

* Lifecycle traces apply suspension and capacity changes on the next admission attempt. They reconcile new and repeated run events, check FIFO order, durable rejection and cleanup, and compare store effects with an independent state machine. Worker slots are occupied by inert tasks. Claims, loss and completion enter at the store observation boundary. The root remains active throughout.
* Mailbox traces send real JSON through the in-process HTTP router. Two participants send, reply, search and read. The ledger tracks the hop budget per run and per message. After each operation, the test compares unread headers and pending counts for both participants with an independent ledger.

## Message hop limits

The [receipt transaction](../agent-operator/src/store.rs) lowers the run's remaining hops when it acknowledges an incoming message with a smaller budget. Starting another thread retains the run's budget. A reply or forward is also limited by the referenced message.

The [operator](../agent-operator/controller/src/feedback.rs) returns HTTP 422 when a send runs out of hops. The [MCP client](../tools/src/main.rs) reports the diagnostic in both text and structured content with `isError` set. No message is created.

| Diagnostic | Meaning |
| --- | --- |
| `message_hops_exhausted` | The referenced message has no hops left. Do not retry replying to or forwarding it. |
| `run_hops_exhausted` | The run has no hops left. Do not retry sending or replying during this run. |

The regression test `reading_the_last_hop_affects_new_threads` checks both cases. Unrelated permission denials remain generic.

## Open specification questions

1. **Ordering across restarts.** Admission is FIFO by durable reservation. What ordering should clients expect for two created runs before either is observed? Test opposite watch orders and relists before promising creation order.
2. **Schedule catch-up.** Define expected ticks across suspension, downtime and time-zone changes. Compare actual scheduled run IDs against a clock-controlled model.
3. **Delivery across failures.** Model the boundary between receipt commit, wake handoff and the caller receiving the reply. Test interruption at each boundary and verify what a retry observes.
4. **Projection lag.** Define when CR status, events and receipts must converge after a lost status update. Test with a second active agent and a failed status write.

The functional tests make no claim about distributed liveness, network transport, actual sandbox startup or process crashes. The [controller fixtures](../agent-operator/controller/src/tests.rs) include separate targeted tests for recovery and concurrency.
