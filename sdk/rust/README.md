# Grove runtime SDK for Rust

Use `grove-runtime` as a path dependency from the Grove checkout. The client reads
`GROVE_RUNTIME_URL`, `GROVE_RUNTIME_TOKEN` and `RUN_ID` inside the sandbox.
Keep the executable in the runtime provider's allowed binaries. OpenShell
substitutes the credential on the outbound request.

```rust
use grove_runtime::GroveRuntime;

async fn serve() -> anyhow::Result<()> {
    let mut session = GroveRuntime::from_env()?.launch().await?;
    let server = start_application(session.config()).await?;
    if session.requires_report("app") {
        session.ready("app").await?;
    }
    server.wait_for_shutdown().await?;
    if session.requires_report("app") {
        session.unready("app").await?;
    }
    Ok(())
}
```

Supply the application functions and wait for the listener to accept clients
before reporting readiness. A successful call acknowledges the operator's state
change. Kubernetes route propagation is asynchronous. A persistent session can
withdraw and report the same service again. Serialize changes per service.

For a one-shot task, call `session.complete(receipt).await?` with a JSON object
containing the task's result fields. The SDK binds the four launch identifiers.
Launch retries require an explicit starting reply. Idempotent reports and
receipts retry transient failures with backoff. The SDK currently covers launch,
service readiness and one-shot results. See the [wire contract](../../docs/contracts.md)
for inbox subscriptions, claims and acknowledgments.
