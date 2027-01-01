# Grove runtime SDK for Rust

Use `grove-runtime` as a path dependency from the Grove checkout. The client reads
`GROVE_RUNTIME_URL`, `GROVE_RUNTIME_TOKEN` and `RUN_ID` inside the sandbox.
Keep the executable in the runtime provider's allowed binaries. OpenShell
substitutes the credential on the outbound request.

```rust
use grove_runtime::{Activity, GroveRuntime, HEARTBEAT};

async fn serve() -> anyhow::Result<()> {
    let mut session = GroveRuntime::from_env()?.launch().await?;
    let mut server = start_application(session.config()).await?;
    loop {
        let ready = server.is_ready() && session.requires_report("app");
        let services: &[&str] = if ready { &["app"] } else { &[] };
        let activity = if server.has_active_turns() { Activity::Busy } else { Activity::Idle };
        session.status(services, activity).await?;
        if let Ok(false) = tokio::time::timeout(HEARTBEAT, server.wait_for_change()).await {
            return session.status(&[], Activity::Unknown).await;
        }
    }
}
```

Implement the application methods in your harness. Use a cancellation-safe
change receiver that returns false on shutdown and retains changes during a
request. Send the complete snapshot immediately, on each change and every
60 seconds. The operator expires snapshots after 180 seconds. A successful
call acknowledges storage. Kubernetes route propagation is asynchronous.

For a one-shot task, call `session.complete(receipt).await?` with a JSON object
containing the task's result fields. The SDK binds the four launch identifiers.
Launch retries require an explicit starting reply. Idempotent reports and
receipts retry transient failures with backoff. The SDK currently covers launch,
runtime status and one-shot results. See the [wire contract](../../docs/contracts.md)
for inbox subscriptions, claims and acknowledgments.
