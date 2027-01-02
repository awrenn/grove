# Signing in to Grove

An account can have multiple credentials. Each identifies the same user and receives the user's [current permissions](access.md). The first administrator uses [certificate bootstrap](../README.md#identity). For subsequent users, choose one of the following paths.

## Request an account

Set the [gateway address](../agent-tui/README.md#connect-without-kubernetes) or select a Kubernetes context. Choose one sign-in command.

```sh
grove login ssh ~/.ssh/id_ed25519.pub --request alice
grove login oidc work --request alice
grove login api --request alice
```

SSH uses OpenSSH signing and a loaded ssh-agent key. OIDC prints a browser URL. Open it on the same machine as the CLI. For an API key, store the returned secret immediately. Grove keeps only its digest. Send only the request ID and username to the administrator. Requests expire after 24 hours.

An administrator verifies the requester and request ID over a trusted channel, then runs the following commands.

```sh
grove credentials pending
grove credentials approve REQUEST_ID
```

Use `grove credentials reject REQUEST_ID` to decline a request. For certificate requests use `grove users pending` and `grove users approve REQUEST_ID`. Approval creates an account. Role bindings determine access. No provider can automatically enroll an account.

## Provision and manage credentials

An administrator can create an account with an initial credential. For OIDC, use the provider's immutable subject identifier. An email address or display name can change.

```sh
grove credentials add ssh alice.pub --user alice
grove credentials add api --user bob
grove credentials add oidc work SUBJECT --user charlie
```

After signing in, a user can list their credentials, add a method or revoke one. A browser sign-in proves ownership when linking a new OIDC identity.

```sh
grove credentials list
grove credentials add ssh ~/.ssh/id_ed25519.pub
grove credentials add api
grove credentials link work
grove credentials revoke CREDENTIAL_ID
```

The add and replace operations accept `--expires UNIX_SECONDS`. API key output contains a secret shown once. Avoid logging it. Certificate management also remains available via `grove identity`.

Administrators can replace SSH or API credentials for an existing account. Replacement requires the same credential type. The operator retires the old credential and creates its replacement in one transaction.

```sh
grove credentials list --user alice
grove credentials replace CREDENTIAL_ID ssh new.pub --user alice
grove credentials replace CREDENTIAL_ID api --user bob
```

## Use a session

After approval or provisioning, sign in with the matching method. Supply the API key through `GROVE_API_KEY` when using API authentication.

```sh
grove login certificate
grove login ssh ~/.ssh/id_ed25519.pub
grove login oidc work
grove login api
```

The CLI stores a bearer JWT in `$XDG_CONFIG_HOME/grove/session.json` (normally `~/.config/grove/session.json` on Linux). Protect this directory. The cache is bound to one gateway address or Kubernetes context and namespace. Use a separate configuration directory for each account. `grove logout` clears the local session. The existing device certificate remains usable. Administrators can invalidate outstanding sessions with `grove users disconnect NAME`.

Sessions last up to 24 hours, capped by credential expiry. On expiry the CLI can sign in again using an available certificate, SSH agent or API key. Interactive Grove startup can prompt for browser sign-in. For unattended commands, renew an expired OIDC session explicitly with `grove login oidc work`. Grove stores no OIDC refresh token. After an explicit revocation, sign in again with a valid credential.

Service tokens issued from a session inherit its exact expiration. For example, a service token requested with five minutes left in the session is valid for the same five minutes. Signing in again leaves existing grants on their original deadlines. Requests authenticated directly by a device certificate without a session receive a 24-hour service token.

## Sign in with a passkey

Sign in to Grove Web with your API key, select your account name, and choose **Register passkey**. Follow the device prompt. Sign out and choose **Sign in with passkey** to test it. Keep a separate recovery credential. The operator supports up to 32 active passkeys per account.

Run `grove login passkey` for the CLI. Use the printed URL on the same machine if the browser does not open automatically. Approve the prompt only when you started that login. The browser returns a signed assertion and state to an ephemeral IPv4 loopback listener. The CLI exchanges that proof with the operator and saves the usual Grove session. A remote shell without a local browser should use another login method.

Use `grove credentials list` to find a passkey by its creation time, last use and ID, then `grove credentials revoke ID` to remove access. This revokes the Grove credential. Delete the saved entry separately in your device's passkey manager.

### Enable passkeys for a deployment

Set Helm value `operator.passkeyOrigin` to the exact public HTTPS origin of Grove Web, for example `https://grove.example.org`, without a trailing slash. Set the web service's `GROVE_ORIGIN` to the same value and `GROVE_PASSKEYS=true`. Rate limit both `/api/login` and `/api/passkey-*` at the ingress. Passkeys are disabled by default.

The operator uses the origin hostname as the relying party ID. Choose a stable hostname and retain another way to sign in before changing it. Registration requires an authenticated account. Registration and sign-in require user verification. The operator stores a public credential, an opaque user handle and one-time ceremony state. Challenges expire after five minutes.

## Configure an OpenID Connect provider

Configure a public native client with authorization code flow and S256 PKCE. Register the IPv4 loopback callback `http://127.0.0.1/callback` with support for an ephemeral port. Configure the Grove operator through Helm.

```yaml
operator:
  oidcProviders:
    work:
      issuer: https://id.example.org/realms/work
      clientId: grove-cli
```

The operator performs discovery, exchanges the code and validates the ID token and nonce. The account binding uses the issuer and subject. Provider claims do not grant permissions. The CLI validates the callback state. The operator consumes a short-lived challenge, including the PKCE verifier, bound to the configured client and redirect URI.

## Trust and verification

The gateway terminates client TLS. It can see bearer tokens, API login secrets and authorization codes, and forwards control requests over a separate TLS connection to the operator. Treat the gateway as trusted for this traffic. Certificate authentication retains its inner mTLS connection. Restrict gateway ingress and rate-limit unauthenticated requests.

The operator signs human sessions with its ES256 issuer key, type `grove-human+jwt` and audience `grove-operator`. Agent service tokens retain their separate type, signing keys and admission checks. Sessions are checked at admission. Expiry alone leaves established connections open. Explicit revocation, replacement and administrative disconnect advance the account revision across credentials. The operator signals fleet streams and publishes the revision for gateways. Gateway disconnects are subject to publication and watch latency.

Verus verifies the authorization and lifecycle predicates in `agent-operator/src/identity.rs`. Rust supplies validated identities, credential records, time and account revisions. Cryptographic verification, TLS, database transactions, networking and event delivery are outside those proofs.

## Local integration test

Run `python3 tests/auth/keycloak.py` from the repository root with Docker, Rust, Python Playwright, Chrome and OpenSSH installed. The test runs a loopback-only Keycloak container with a temporary realm, local CLI processes, a disposable ssh-agent, and a gateway and operator backed by an in-memory Kubernetes fixture. Only the test provider allows HTTP on numeric loopback. The test deletes the container when it exits.
