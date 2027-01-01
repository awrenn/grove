# Agent identity and external service access

Grove assigns a signing key to the Kubernetes Agent UID during reconciliation. It survives sleep and new runs. Deleting and recreating the Agent gives it a new principal even when the name is reused. The operator holds the private keys in SQLite. Protect the volume and its backups as signing credentials.

The runtime and tools can each obtain a ten-minute identity proof. The operator verifies this proof and checks deployment policy before signing a five-minute bearer token with a separate deployment key. Companions retain their [run-local identities](contracts.md#workload-identity) only. Human login, inbound service grants and OpenShell authentication remain separate.

## Configure access

The chart enables the issuer by default. It creates the grove-issuer TLS Secret and ConfigMap unless you supply both with `issuer.useExisting: true`. Setting `issuer.enabled: false` disables this exchange and discovery. Application port exposure is configured separately with `allowWorkspaceAccess`.

External access starts with no grants. This example authorizes only the tools member of one Agent. Substitute the actual Agent UID.

```yaml
federation:
  publicOrigin: https://identity.example.org
  grants:
    - agentUid: 9d54bb62-53ca-4f52-b4a1-319538870031
      member: tools
      audience: https://inventory.example.org
      scopes: [inventory.read]
```

One grant must cover the exact UID, member (`agent` or `tools`), audience and every requested scope. There are no wildcards. Update the Helm release to change grants.

The default origin is the cluster issuer. For external verification, set a stable HTTPS origin without a trailing slash or path. Arrange trusted TLS and routing to the operator's discovery listener on port 9443. Restrict ingress to the verifier or trusted frontend and expose only the discovery GET paths it needs. The chart creates no public ingress. Changing the origin changes both issuer identifiers.

## Obtain a token

Use the existing OpenShell provider channel and its injected bearer credential. Supply the current run UID from `GROVE_RUN_ID`. The runtime uses POST `/v1/runtime` with `op`. Tools use POST `/v1/call` with `action`. These are private Grove JSON APIs.

The runtime launch response includes `identity.subject_token` and `identity.expires_in` when available. To renew or recover from a transient launch signing failure, send the following runtime request.

```json
{"op":"identity","run":"<run-uid>"}
```

Tools can request their own proof with `{"action":"identity","run":"<run-uid>"}`. An exchange can include that member's `subject_token` or omit it to have Grove mint and verify a fresh proof in the same call.

```json
{"action":"exchange","run":"<run-uid>","audience":"https://inventory.example.org","scope":"inventory.read"}
```

The response contains `access_token`, `token_type`, `expires_in`, `scope` and `jti`. Separate multiple scopes with spaces. Send the bearer token only to its intended service over TLS. Keep tokens out of logs, prompts and archives. Renew on demand. The provider must still match the live claimed run and member, even with an explicit proof.

## Verify tokens

Pin the expected issuer and use its `/.well-known/openid-configuration` and `/jwks` paths. This metadata supports key discovery. Grove does not implement interactive OIDC login here.

| Use | Issuer relative to origin | Required JWT type | Audience |
| --- | --- | --- | --- |
| Internal proof | `/identities/<agent-uid>` | `grove-identity+jwt` | Full federation issuer URL |
| External service | `/federation` | `grove-federation+jwt` | Exact configured audience |

An external service needs only the federation issuer. Resolve `kid` within its trusted JWKS, require ES256, verify the signature, type, issuer, audience, issue and expiration times, then enforce the expected `sub` (`agent:<agent-uid>`), `agent_uid`, `member` and required scopes. Record `jti`, `run_uid` and `revision_uid` for audit. Never select a trust root from an unverified token.

## Rotate and revoke

Use an enrolled administrator's mTLS credentials.

```sh
grove agent request '{"action":"rotate-identity-key","name":"shepherd","uid":"<agent-uid>"}'
grove agent request '{"action":"revoke-identity-key","name":"shepherd","uid":"<agent-uid>","kid":"<agent-key-id>"}'
grove agent request '{"action":"rotate-federation-key"}'
grove agent request '{"action":"revoke-federation-key","kid":"<deployment-key-id>"}'
```

Rotation retains the previous public key for eleven minutes. Revocation removes the selected key from discovery and replaces it if active. Discovery advertises a 30-second cache lifetime. Refresh on an unknown key ID. A deployment key revocation affects all agents using that key.

Suspension, run termination and grant withdrawal block new exchanges once observed. Previously issued external tokens can remain usable until expiry. Revoking an agent key cannot invalidate a deployment signature. Offline verifiers may continue using cached keys.

SQLite records exchange policy decisions in `sts_events` and administrative key changes in `sts_key_events`. Failures before the policy check, including invalid provider credentials, do not produce exchange decision records.
