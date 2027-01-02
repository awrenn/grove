# Grove Web

A touch and keyboard client for Grove. Use Node.js 22 or newer. There are no runtime packages to install. Run the commands here from `agent-web`.

## Try it locally

```sh
npm run demo
```

Open [the local demo](http://127.0.0.1:4173). All fixtures live in the current browser tab. Refresh the page to reset them. Demo mode never opens a Grove connection.

## Connect to Grove

```sh
GROVE_GATEWAY=grove.example.org:443 npm start
```

When connecting to an internal gateway Service whose certificate uses the public DNS name, set `GROVE_GATEWAY_SERVER_NAME` to that certificate name. The client uses it for TLS verification and SNI.

Use the network listener described in [the gateway guide](../docs/wake-gateway.md). For a private CA, set `GROVE_GATEWAY_CA` to its trusted PEM bundle. The web server needs no kubeconfig, service account, operator credentials or local Grove identity. Use your own existing [Grove API key](../docs/human-login.md) to sign in. Click the account name to sign out.

The default listener is HTTP on 127.0.0.1:4173 for local use. A phone needs an HTTPS origin it can reach. Put a TLS reverse proxy in front of the web service, preserve the original Host, pass the browser Origin unchanged, and turn off buffering for the fleet event stream. Allow long-lived connections. Avoid recording request bodies and cookies. Configure login rate limiting on the proxy. The origin must match the browser URL exactly, without a path or trailing slash.

```sh
GROVE_ORIGIN=https://web.example.org GROVE_GATEWAY=grove.example.org:443 npm start
```

`HOST` and `PORT` change the listener. Keep its plain HTTP port private. Use a single web replica or sticky sessions. The service exchanges each API key for an operator session over TLS, stores the session in process memory, and sets an opaque HttpOnly, SameSite=Strict cookie, Secure on HTTPS. Restarting clears all web sessions. Logging out closes this browser session. Operator expiry, revocation and RBAC still apply. The server accepts a fixed set of calls for history, mailbox, suspend, resume and retirement. It does not offer arbitrary operator calls or select a gateway from browser input.

## Controls

- Tap an agent to open its details. Choose Tree, Runs or Field at the bottom on phones. On desktop, press 1, 2, 3 or c. Use arrows to navigate, / to search, Shift+S to show hidden agents, z for the cave and ? for help.
- Chat (m) opens the agent's Grove mailbox. It requires a chat grant. It does not attach to a Codex app-server thread. Enter sends and Shift+Enter adds a line. Chat follows the latest message through queueing, startup and work until a reply or a terminal outcome. The dots show run activity. A failed turn shows its run ID prefix when available. Review & retry puts the message back in the composer for confirmation. Check whether an action already completed before sending again. Transient mailbox reads retry after 1, 2 and 4 seconds. An unconfirmed send is never replayed automatically.
- Create subagent (w) opens a fresh Wizard Tower conversation. Tab and Shift+Tab cycle between chat and the form. Editing a draft grants no permission to create. Review and explicitly file the application to ask the selected agent to act. A receipt means delivered. Creation requires a matching reply and a visible child with the reported owner and UID.
- Use s to confirm suspension or resumption. Shift+R starts retirement and requires typing the name. Retirement is permanent.
- The browser consumes fleet snapshots and deltas, loads history on demand and refreshes only the selected mailbox while waiting for a reply. Search text and drafts live in the current page. Closing chat, losing the session or reloading can discard drafts. Check delivery before repeating an interrupted request.

## Returning to Grove

The browser saves navigation in local storage per site and signed-in account. It remembers the page, agent and run IDs, folded branches, visibility of suspended agents, cave, scroll offsets, mobile details and whether regular chat was open. Preferences survive sign-out. Clear site data to remove them on a shared device. If browser storage is unavailable, Grove still works without persistent navigation.

On reload, the client waits for a fresh fleet snapshot. Field follows the selected agent between the meadow and the cave. Runs checks the current history page and falls back to another run for the same agent when possible. Regular chat reopens only for the same visible, enabled agent and reads the mailbox again with the current session. The navigation record excludes credentials, messages, drafts, search text and Wizard Tower forms.

## Shared navigation rules

The TUI compiles [the selection policy](../agent-tui/src/ui/navigation.rs) natively. The web client calls the same Rust functions through `public/navigation.wasm`. Both clients resolve visible IDs locally before choosing a row. Each client manages its own data, input, rendering and persistence. Verus checks the selection bounds, fallback order and cave decision on the Rust source. The browser tests cover the Wasm interface separately.

The Wasm asset ships with the web app. To rebuild it from `agent-web` with the same compiler as CI, use the following commands.

```sh
rustup target add wasm32-unknown-unknown --toolchain 1.92.0
RUSTUP_TOOLCHAIN=1.92.0 ./build-navigation
RUSTUP_TOOLCHAIN=1.92.0 ./build-navigation --check
```

Run `make verify` at the repository root for the proofs. The browser policy allows Wasm compilation with `wasm-unsafe-eval`. If Wasm is blocked, exact selection still works and unmatched selections fall back to the first visible row.

## Local checks

```sh
npm test
./test/local-gateway.sh
uv run --no-project --with playwright==1.64.0 playwright install chromium
uv run --no-project --with playwright==1.64.0 python test/browser.py
```

The Node tests use OpenSSL to create a temporary certificate. The gateway test builds the Rust CLI and uses the operator's local enrollment fixture with synthetic accounts and an in-memory Kubernetes client. The browser walkthrough exercises the demo on desktop and phone-sized Chromium viewports. No test needs a live deployment.

## Passkeys

Follow [passkey setup](../docs/human-login.md#sign-in-with-a-passkey) to enable registration, browser sign-in and CLI login. The web process forwards WebAuthn challenges and responses to the operator. Keep the web origin dedicated to trusted Grove content.

Run `uv run --no-project --with playwright==1.64.0 bash test/passkeys.sh` with Playwright Chromium installed to exercise the real controller, gateway, web server and CLI on loopback. The test creates a virtual authenticator and a temporary Grove identity. It checks login, assertion replay, CLI handoff, revocation and old-session rejection.
