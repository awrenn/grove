# Faster inventory retries on ARM64

All ten measured chats reached ready and returned the expected acknowledgment. Both first-time provisioning trials also passed. The same three existing peer runs remained active. The test agents, demands, tools services and sandboxes were removed. Normal home and archive retention applies.

| Median | Standard before | Standard after | Kata before | Kata after |
|---|---:|---:|---:|---:|
| Launch to usable chat | 6,606 ms | 5,697 ms | 8,718 ms | 8,121 ms |
| Launch to rendered acknowledgment | 6,919 ms | 6,108 ms | 9,232 ms | 8,735 ms |
| Runtime POST to inventory | 2,575 ms | 1,348 ms | 3,189 ms | 2,720 ms |
| Enter to rendered acknowledgment | 407 ms | 406 ms | 608 ms | 610 ms |

[Chat samples](cold-chat-retry-2026-12-30.csv) and [ingress timings](cold-chat-retry-2026-12-30-ingress.csv) show the biggest change before the first inventory request. The largest gap between observed tools DNS mappings was 373 ms across ten measured launches. In the four earlier existing-home traces, each launch had a gap of at least 2,263 ms. The updated client made an estimated median six attempts on standard and nine on Kata, with a maximum of twelve. The earlier four traces had two to six attempts. This test did not measure concurrent wakeups.

## Deployment and method

The staging upgrade changed only the ARM64 harness inventory retry loop. The [example harness](../../examples/codex/harness.py) uses the same optimization for direct tools. The split-server configuration uses a separate inventory client.

- Previous image digest was `sha256:b846632e75edcd142b33ade44581b00bebb50367b45a42f299916d8babdba3a0`.
- Updated image digest was `sha256:eb4e0a5af6f3d00ea21db284871eb84b3c1e43e576478f46a734e1e27903797b`.

During the first four seconds of discovery, TCP and TLS get a 250 ms timeout. Each attempt counts toward the 250 ms retry interval. Once connected, the socket gets a two-second timeout for the request and response. After the fast window, connection attempts get two seconds too. The overall discovery deadline remains 125 seconds. This can increase the number of connections during startup, and a link needing more than 250 ms for every handshake may have to wait for the fallback.

The [earlier chat benchmark](cold-chat-2026-12-30.md) and this repeat used five cold launches per runtime on existing homes, alternating standard and Kata on ARM64. A separate initial provisioning launch per runtime is excluded. The benchmark used a fresh direct TUI chat with a synthetic acknowledgment and checked both the requested and running image digests. See the original report for timing definitions. The [ingress trace method](cold-chat-ingress-2026-12-30.md) uses DNS mappings to estimate attempt counts. The earlier ingress trace includes two existing-home trials per runtime. Timing comparisons across separate runs include scheduling variance.
