# Credential lifecycle

Design proposal · [Agent principals](agent-principals.md) · [Agent revisions](agent-revisions.md)

## Example consumer

A deployment can enroll a messaging client as a non-admin Grove device. A scheduled job runs the Grove CLI every six hours, obtains 24-hour service grants and publishes the complete set to a Kubernetes Secret. The client reads the projected files on connection. The job cannot renew the device certificate stored in a separate Secret.

That separation limits what the job can change. It also means successful grant refreshes can hide a looming outage when the device certificate expires. Track both deadlines independently.

## Credential inventory

| Material | Intended owner | Lifecycle |
| --- | --- | --- |
| Human device certificate | Enrolled user | Renew through device enrollment. Revoke lost devices. |
| Machine identity | Deployment administrator | Bootstrap once, renew under a dedicated machine policy, withdraw on decommission. |
| Service grant | Caller | Bind to one target Agent UID and service. Refresh before expiry and support individual revocation. |
| Workload proof | Operator and authorized run member | Issue at admission and fence on run retirement. |
| Agent signing key | Operator | Rotate with verification overlap. Remove compromised keys from trust. |
| External provider credential | OpenShell provider or designated custodian | Deliver only to the authorized workload. Verify withdrawal with the provider. |

The [gateway contract](../docs/wake-gateway.md) describes current service grants and key rotation. Admission checks expiry. Existing gateway streams close on an explicit account disconnect or forced agent suspension. Revoking a grant blocks new admissions. Issuing a replacement grant alone does not disconnect a caller.

## Proposed lifecycle

1. **Declare.** Record owner, purpose, allowed targets, custodian, renewal authority and withdrawal procedure. Store references in revisions. Never embed secret values in an Agent spec, revision, log or audit event.
2. **Issue.** Authenticate the caller, resolve current permissions and record the issued identifier, expiry and authorization decision. Keep issuance separate from gateway traffic.
3. **Refresh.** Renew early with jitter and bounded retries. Check every returned UID, service and expiry before publishing a complete generation. Retain the previous usable generation on partial failure. Alert on remaining lifetime, including the issuer credential's lifetime.
4. **Rotate.** Confirm consumers have loaded a new generation before retiring the old one during routine rotation. For compromise, revoke first and accept temporary unavailability.
5. **Withdraw.** Stop renewal, revoke outstanding grants, fence live sessions and remove projected copies. Track provider-side withdrawal separately. Deleting a Kubernetes Secret cannot invalidate a copy already delivered.

## First milestone

Give the messaging client a machine principal with access only to its selected services. Evaluate a projected Kubernetes ServiceAccount token with a Grove-specific audience as bootstrap proof. Validate issuer, audience, namespace and immutable ServiceAccount UID. Keep the CLI as the issuance client. Investigate a narrow issuance endpoint so renewal no longer requires namespace-wide pod port forwarding.

Expose last successful refresh, next expiry, renewal failures and withdrawal status without exposing credentials. Decide whether jobs publish credentials centrally or clients refresh their own. Prefer the existing separate job until we can demonstrate narrower privileges and equivalent failure recovery.

## Failure tests

- [ ] Verify grant withdrawal during a live connection and after a target is
  recreated. Check the old UID loses its WakeDemand and the new UID requires
  its own grant.
- [ ] Test renewal under simultaneous startup and issuer load. Include expiry and
  renewal failures in the [telemetry budget](scaling.md).
- [ ] Simulate an unavailable issuer, expired device certificate, one failed grant in a batch, delayed Secret projection, emergency signing-key revocation and a deleted then recreated ServiceAccount. Verify no partial publication, no credential leakage and no new admission after expiry. Measure when existing streams close after explicit revocation.

[OpenShell credential custody in OpenClaw Enterprise](https://docs-enterprise.openclaw.org/reference/credential-sources/openshell/) is useful background on delivery and withdrawal boundaries.
