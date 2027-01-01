# Agent principals

Design proposal · [Agent revisions](agent-revisions.md) · [Credential lifecycle](credential-lifecycle.md)

## Who is calling?

A monitoring agent should be able to read a status service on another agent under its own authority. The target should know that the monitoring agent called, which run initiated the request and whether a person triggered the work. A scheduled wake needs no human session.

## Existing identities

Grove already has [durable agent bindings and explicit storage transfer](../agent-operator/controller/src/identity.rs), [run-local workload identities](../agent-operator/controller/src/workload.rs) and [authenticated mailbox delivery](../docs/flows.md). The [service token issuer](../agent-operator/controller/src/human/tokens.rs) currently derives a human subject from an enrolled device.

Extend that separation. An agent principal identifies the enduring caller. A workload credential proves which live process may act for it. A target service grant authorizes a particular connection.

## Proposed rules

- Bind the principal to the immutable Agent UID within its issuing Grove deployment. Keep it stable across sleep, model changes, revisions and run replacement.
- Grant access explicitly to the agent principal. Creation, ownership and a human's access to the agent confer no outbound permissions.
- Keep the agent, its tools and its companions distinguishable. Allow only authorized workload members to exchange their identity for a service grant. Keep signing keys outside the sandbox.
- Preserve the initiator for audit. A person asking the monitoring agent to perform work does not automatically delegate their privileges. If delegation becomes necessary, define it separately with a bounded purpose and expiry.
- Recreating the same name produces a new principal. Transferring a home or mailbox must never silently transfer grants.

## First implementation to explore

Extend GroveRoleBinding subjects with an explicit agent UID. Reuse the existing target selector and service role. In the example, grant the monitoring agent the status role on the intended destination. Leave direct application access and other services ungranted.

The operator verifies the calling member, live source run, source Agent UID and current target policy before issuing a short-lived grant. Bind it to the destination Agent UID and service. Include the source principal and run as provenance. The gateway verifies published authorization state before acquiring demand. A denied request must leave a sleeping target asleep.

Publish source retirement and suspension state so the gateway can fence existing connections without adding the operator to the byte stream. Define how stale that state may be before admitting agent callers. Avoid cyclic wake chains by limiting automatic downstream activation and recording the originating request.

## Acceptance cases

Automatic [wake enrollment](../docs/wake-gateway.md) establishes target availability.
Test caller authorization separately from registration and the live holder set.

- [ ] A scheduled monitoring run can read the allowed service. A companion, an unrelated agent and the same agent requesting another service are denied.
- [ ] Sleep and wake preserve grants. Proof from the previous run cannot mint another grant.
- [ ] Removing the binding or suspending the source closes affected streams within the documented revocation interval. Other callers remain connected.
- [ ] A same-name replacement with the original home receives no inherited authority. Audit records still identify the original caller.

[OpenClaw Enterprise's agent identity model](https://docs-enterprise.openclaw.org/reference/agents/deployment/) provides a comparison for principal lifetime.
