# OpenShell cold launch on ARM64

[Twenty trials with host timestamps](openshell-cold-2026-12-30.csv) measured a Python marker from scheduling. Each cell reports a median of five independent launches, with the observed range in parentheses.

| Runtime | Plain Kubernetes | OpenShell | Difference of medians |
|---|---:|---:|---:|
| Standard | 608 ms (591–899) | 2,113 ms (2,016–2,342) | +1,505 ms |
| Kata | 3,143 ms (3,119–3,223) | 3,806 ms (2,713–4,037) | +663 ms |

Kata was more variable under OpenShell. One OpenShell trial beat every plain Kata trial. The sample cannot establish a fixed cost per launch.

## OpenShell milestones

| Interval | Standard median | Kata median |
|---|---:|---:|
| Kubernetes driver starts creation to gateway CreateSandbox completion | 304 ms | 280 ms |
| Workload scheduled to supervisor startup | 588 ms | 577 ms |
| Supervisor startup to start of gateway policy fetch | 1,339 ms | 3,049 ms |
| Policy fetch start to boundary attachment | 106 ms | 89 ms |
| Attachment to first process | 27 ms | 28 ms |
| First process to host log marker | 9 ms | 80 ms |

Do not add these medians. Gateway creation overlaps scheduling. The [supervisor](https://github.com/ai-openshell/openshell/blob/v0.1.14/crates/openshell-supervisor/src/lib.rs#L1245-L1269) awaits discovery of the workload image policy through the [boundary client](https://github.com/ai-openshell/openshell/blob/v0.1.14/crates/openshell-sandbox-backend/src/runtime.rs#L1901-L1906) before fetching gateway policy. The long interval includes concurrent pod and VM startup.

In rounds 3–5, keyed Kubernetes event watches also recorded local receipt times for the bootstrap and workload container Started events. On Kata the workload Started event preceded policy fetch by 33–37 ms. On standard the gaps were 92, 1,155 and 1,133 ms. In that first standard trial, 1,004 ms had already elapsed between bootstrap and workload Started events, versus 111 and 192 ms in the next two. Event delivery can lag the actual start. To isolate the remaining delay, measure boundary connection attempts, supervisor registration and DiscoverPolicy request and response times alongside the container events.

## Method

On December 30, 2026, the Grove staging environment on ARM64 ran five serial rounds of four paths. Odd rounds ran plain standard, OpenShell standard, plain Kata and OpenShell Kata. Even rounds reversed the order. Each trial started a new pod. A preliminary pass identified skew between guest and host clocks, so the results use a separate repeat with Kubernetes log timestamps for every path.

All workloads ran on worker-1 as UID and GID 10001 with capabilities dropped and privilege escalation disabled. They used the same cached Grove Codex image (digest `sha256:b846632e75edcd142b33ade44581b00bebb50367b45a42f299916d8babdba3a0`), 2 CPUs, 4 GiB and one pre-provisioned disposable local-path claim mounted at `/sandbox/data`. The command started Python 3.14, recorded a timestamp, checked its UID, wrote the marker to a unique file, flushed the same value to stdout and slept. The comparison used the default runtime and `kata-qemu-runtime-rs`. The standard and Kata paths both used the stock OpenShell 0.1.14 gateway, dedicated supervisors, mandatory Landlock, no network grants and no providers for their OpenShell trials. Plain pods had no service account token.

The main interval starts at the Kubernetes Scheduled event for the workload pod and ends at the host-side log timestamp of the marker. It captures the guest-to-host logging path. This avoids comparing guest clocks against cluster clocks. It assumes synchronized scheduler and node clocks. The same-node supervisor milestones come from OpenShell logs. The gateway span runs from the driver's first creation log to the gateway reporting successful CreateSandbox. Scheduling overlaps that span. The supervisor-to-policy interval includes waiting for the workload boundary. It is not all supervisor CPU time.

Submission timings are descriptive only. Plain creation used kubectl directly. OpenShell used kubectl exec to invoke the CLI with a temporary policy file. The synthetic command excludes Grove reconciliation, tools, identity providers, the chat UI and inference. These results cannot be subtracted directly from the [full cold chat measurements](cold-chat-2026-12-30.md).

All 40 preliminary and repeat marker files were verified on the test volume. Cleanup checks covered all 22 OpenShell sandbox IDs including setup trials, supervisor and workload pods, services, network policies, temporary CLI policy files, the test PVC and its PV.
