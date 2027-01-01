# Tools inventory during cold chat startup

All six launches first resolved the tools service before Grove granted ingress. All six reached inventory on a later attempt, after the grant. The last two DNS mappings in each launch were 2.26–2.28 seconds apart. An agent can spend much of a retry interval waiting even after the controller publishes the route.

| Existing home | First tools DNS mapping | Ingress grant observed | First inventory GET | Grant to GET |
|---|---:|---:|---:|---:|
| Standard 1 | 3,718 ms | 4,546 ms | 5,997 ms | 1,451 ms |
| Kata 1 | 5,303 ms | 6,928 ms | 7,849 ms | 921 ms |
| Standard 2 | 3,261 ms | 6,395 ms | 8,598 ms | 2,203 ms |
| Kata 2 | 5,289 ms | 7,408 ms | 7,888 ms | 480 ms |

The final column includes network propagation and the successful request. It is an observed interval, not a measured speedup. All six acknowledgments passed. The two test agents, their wake demands, sandboxes and tools services were removed. Existing peer runs were unchanged. Normal home and archive retention applies.

The agent and tools service have different readiness conditions. The agent can receive launch settings and try to fetch its tool catalog while the tools endpoint is still closed. This happens on both standard and Kata.

## Order of operations

1. Grove [reserves the tools DNS name](../../agent-operator/controller/src/runtime/admission/native.rs) and creates an ingress policy with no allowed sources. The Kubernetes Service points to the tools supervisor on port 9443.
2. The operator waits for both sandboxes to reach Ready, verifies the pair and revision, then [grants ingress](../../agent-operator/controller/src/runtime/admission/native.rs). EndpointSlice readiness alone cannot confirm that this has happened.
3. The cleanroom agent built its configuration before starting the chat process. Its standalone inventory loop tried immediately, with a two-second socket timeout and a 250 ms delay between attempts. Publishing the route did not wake a waiting attempt. See the [follow-up retry experiment](cold-chat-retry-2026-12-30.md).

## How to read the trace

The [follow-up data](cold-chat-ingress-2026-12-30.csv) are from separate launches in the same staging environment as the [initial profile](cold-chat-2026-12-30.md). Trial 0 is initial provisioning. Trials 1 and 2 are cold launches on existing homes. All times are cumulative milliseconds from starting the TUI. The observer joined each run to its own tools service and sandbox. It used client receipt times from Kubernetes watches for Service creation, EndpointSlice ready and NetworkPolicy permission for 9443. Supervisor logs supplied tools process start, first agent runtime POST, tools policy DNS mappings (attempt proxies), port 9443 failures and the first allowed inventory GET. Space-separated values represent multiple events. A missing failure log does not establish a successful connection.

A policy update records intent. It cannot tell us the exact time of dataplane enforcement. The trace does not directly observe client-side socket errors, and watch delivery and clock skew limit precision.

## Client control

A local loopback TLS fixture ran the unmodified inventory function against a trusted temporary test certificate. A ready endpoint completed in 7 ms. Closing the first connection immediately led to another connection 252 ms later. Accepting the first connection but stalling the handshake led to another connection 2,254 ms later. This reproduces the longer retry interval without a VM. It does not identify which socket operation timed out on ARM64.

## Recommended experiment

Notify the waiting harness after the operator successfully publishes the exact run's verified tools route, with a bounded retry for network propagation. Keep the existing checks and default-deny policy. Compare against these traces with the same homes and separately log client connect, TLS and response timings. Test delayed publication, missing and stale signals, denied admission and an unaffected neighbor.
