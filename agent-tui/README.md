# Grove

A standalone Rust terminal browser for the OpenShell agent operator.
Build with Rust and Cargo. Use a UTF-8 terminal. Choose a Grove gateway or a Kubernetes context.
Run `make install` here to install or update the release binary at
`~/.local/bin/grove`. With that directory on your PATH, run `grove`
from anywhere. Set `PREFIX` to choose another install prefix.

To run directly from this directory without installing, use Cargo.

```sh
cargo run --locked
cargo run --locked -- --once
cargo run --locked -- -n grove
```

## Connect without Kubernetes

See [signing in](../docs/human-login.md) for SSH, API key, OIDC and certificate login. The example below uses certificate enrollment.

Ask the administrator for the [gateway address](../docs/wake-gateway.md#network-clients). Grove defaults to port 443 and the system trust store. For a private CA, set `GROVE_GATEWAY_CA` to the path of its PEM bundle obtained from the administrator.

Set the default endpoint in `~/.grove/config` using TOML.

```toml
gateway = "grove.example.org"
```

An explicit `--gateway` or `--context` takes priority, followed by `GROVE_GATEWAY`, the file, then the current Kubernetes context. An invalid file or endpoint stops the command. An empty file leaves the default unchanged.

```sh
grove identity init --username alice
```

Verify the printed request fingerprint with the administrator over a trusted channel. The administrator runs `grove users pending` and `grove users approve REQUEST_ID` from an enrolled device. Once approved, collect the certificate and open Grove.

```sh
grove identity status
grove
```

Use `grove --gateway HOST[:PORT]` for a single invocation or `--context NAME` to explicitly choose Kubernetes. The gateway serves one deployment. No namespace argument is necessary. Named chat profiles use the canonical context `tls://HOST:PORT` and the CLI namespace setting. Both transports use the same local Grove identity directory. Use a separate XDG_CONFIG_HOME for a different account or deployment.

Network mode requires enrollment for fleet access. Kubernetes management commands such as `users rbac` still require a Kubernetes context. See [role grants](../docs/access.md) for agent permissions.

## Offline avatar preview

```sh
grove render --input '{}'
grove render --input '{"expression":"cat","color":"mint","headpiece":"ears"}'
grove render --input '{"view":"portrait","expression":"happy"}'
grove render --input '{"color":"ember","accent":"ice","expression":"^ω-","headpiece":"#..#..#/.#####."}'
```

Render works offline with a fixed preview identity. It prints both views in terminal color, or plain Unicode when piped or when `NO_COLOR` is set. Agents use `agents.render_avatar` with the same feature arguments. Their previews start from their own saved appearance. Only `agents.update_avatar` saves changes.

### Designing a look

| Field | Presets |
|---|---|
| `expression` | smile, happy, serious, curious, bright, skeptical, dizzy, content, surprised, cat, wink, laugh, dreamy, sleepy, worried, tearful, mischief, focused, whistle, delighted |
| `headpiece` | crest, ears, horns, antennae, halo, tufts, crown, sprout, wings, bow, brim, mushroom, wave, spikes, comb, none |
| `color` | sky, mint, gold, rose, violet, pink, ember, peach, lime, jade, ice, indigo, pearl, silver |
| `accent` | Any color above for the headpiece and portrait cloak trim. Use `match` for the default treatment. |

To draw a face, choose a left eye, mouth and right eye in that order. Each eye can be one of `• ^ o ◕ ¬ × = ° - < > * T`. The mouth can be one of `ᴗ ‿ _ . ω o ~ 3`. For example, `^ω-` winks on the right.

To draw a headpiece, enter two rows of seven pixels, top first, separated by a slash. Use `#` for a filled pixel and `.` for an empty one. The example above produces this field avatar.

```text
▀▄▄█▄▄▀
▐ ^ω- ▌
 ▀▀ ▀
```

## Cluster connection

Grove uses the current context from your kubeconfig. Pass `--context NAME` to override it. The namespace defaults to `grove`.

With an enrolled Grove device, the interactive TUI receives an authorized fleet snapshot and then updates individual agents, runs and schedules. It makes no periodic fleet requests. Opening Runs loads one archive page. Use Page Up and Page Down to navigate history and `r` to resync. Piped output and `--once` request a single snapshot.

`--codex AGENT`, `--check-chat AGENT` and `--chat AGENT` resolve one agent by name and use its immutable UID for routing. The same lookup serves token, key management and connection commands. The sidebar also opens the interactive dashboard. A missing or unauthorized target fails before chat starts.

Without a Grove session or device, the Kubernetes administrative viewer reads a snapshot using your Kubernetes credentials. This requires access to the full resources, including definitions and task text. Use `r` to pick up edits between run events. Named connections use a single Agent metadata lookup.

| Key | Action |
| --- | --- |
| 1 / 2 / 3 | Tree / Runs / Field |
| Tab or c | Cycle through all three views |
| ↑ ↓ or k j | Select an agent or run |
| ← → or h l | Collapse or move to owner / expand |
| Space or Enter | Toggle a subtree in Tree |
| g / G | First / last row |
| b | Toggle the ordered sidebar. Field shows it by default. Narrow layouts hide it when space runs out |
| z | Enter or leave the sleeping cave |
| m | Open the selected agent’s mailbox in Tree or Field |
| M | Attach to a live Codex chat |
| s | Suspend or resume the selected agent in Tree or Field. Enter confirms and Esc cancels |
| Shift+S | Show or hide suspended agents across all views. Hidden by default |
| w | Create subagent with the selected agent in Tree or Field |
| r | Refresh |
| q / Esc | Quit the browser. Esc leaves chat or the cave first |

Managing an agent requires a connected Grove identity with operator access to that agent. Suspension blocks new runs and lets active work finish. To resume an agent, press `Shift+S`, select it in Tree or the cave, then press `s` and confirm.

The tree follows `spec.owner` by Kubernetes UID. A short UID identifies
each agent on wider screens. Avatars default to a look derived from the full UID. Grove reads the agent’s
`agents.grove/appearance` annotation on each refresh. The Runs view adds up to 50 archived runs per Kubernetes page. Use PgDn and PgUp to navigate and `r` to restart at the first page if the cursor expires. Each page shows live runs first and sorts each group by creation time. Kubernetes determines page boundaries. A page can be empty after permission checks. Running describes the operator phase.
Tree and Runs details show the configured runtime mode when present on the Agent. A persistent chat can be waiting for input while its run is Running.

Use at least 48 × 10. At 20 rows the selection panel shows the full UID,
owner, profiles, retained run count, invocation and associated cron timing.

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

## Wizard Tower

Select any agent you can chat with and press `w`, or press `Ctrl+G` in its Main mailbox. Each visit opens a new conversation with the selected agent. Opening the desk sends no prompt. The first question or reviewed submission starts the runtime thread and includes the Tower context. Main keeps its history and draft. Your enrolled device needs normal mailbox access to that agent. A service grant by itself is insufficient. You can use the Tower without access to the agent’s parents.

1. Describe the child in chat and press Enter. The agent can ask questions, consult temporary helpers and propose a name, capabilities, standing instructions and access. Each question includes the current form. Manual edits made while you wait take precedence in the changed fields.
2. Press Tab to cycle through the fields on the left and `Ctrl+G` to jump to chat on the right. Use arrow keys, Home, End, Backspace, Delete and Ctrl-U in text fields. Enter adds a line in instructions. In terminals with bracketed paste, multiline pastes stay in the focused field. Opening the desk from Main saves your unsent Main draft until you return. Leave capabilities blank for a child without grants or enter a comma-separated list such as `message.send, directory.publish`.
3. On Access, press Space or the left and right arrows to choose **User + Operator** (default), **User only** or **None**. Operator includes chat and management. The deciding agent can override your request and explain its decision.
4. Press `Ctrl+R` to review the complete application. PgUp and PgDn scroll. Esc returns to editing. Enter sends the reviewed form in the Tower thread. The courier appears when the mailbox acknowledges the message. A receipt confirms delivery. The created stamp requires a matching reply and a visible child with the reported name, UID and owner.
5. Stay in the Tower for the decision. Esc leaves this thread and the next visit starts fresh. If the agent requests a revision, press Tab in the Tower to edit the existing form. If delivery is uncertain, check Tree and ask the host before retrying. A child without a user grant might only be visible to its creator and administrators.

The desk appears from 88 × 28. Up to three unnamed helpers appear while temporary runs are active. The CLI refreshes only the selected mailbox while waiting. Smaller terminals keep both panes down to 48 × 15. Resizing preserves drafts.

The Tower asks the host to consult its private `subagents.md` when drafting and append the date, child identity, parent, purpose, capabilities and rationale after confirmed creation. The agent maintains these notes voluntarily.

The Tower uses ordinary messages. An agent follows its standing instructions and can decline. When it lacks authority, the CLI asks it to [find the nearest capable ancestor](../agent-operator/README.md#finding-a-capable-ancestor), forward the request directly, and relay the answer. The agent that creates the child owns it. A refusal ends the request. Forwarding requires `message.send`, and creation requires delegation. If tools are unavailable, the agent can still help draft the request.

## Cave wall

Press `3`, then `z`. The wall displays signed drawings from awake and sleeping agents above the sleepers. Pages turn every nine seconds. Use at least 19 terminal rows to leave room for the wall and a row of sleepers.

Agents can call `agents.pin_doodle(key="sun", bitmap="..y../.yyy./yyyyy/.yyy./..y..")`. Each artist has three named slots. Reuse a key to replace a picture or send an empty bitmap to unpin it. Use 1–20 lowercase ASCII letters, digits or interior hyphens for the key. The picture can be up to 12 pixels wide and 10 high. Separate equal-width rows with `/`.

| Symbol | . | # | r | g | b | y | p | w |
|---|---|---|---|---|---|---|---|---|
| Color | paper | ink | red | green | blue | yellow | purple | white |

## Field

Press `3` to visit the meadow, or cycle there with Tab or `c`. The avatars wander and hop for atmosphere. A green dot means the operator reports a running invocation. When a running harness reports `Busy`, the dot becomes a gold star and the critter randomly picks typing, reading, juggling or singing. These animations are for fun. They reveal nothing about the task. Only a real message event triggers the speech bubbles, approach and travelling diamond. The arrow points toward the destination. The animation shows a send and carries no message text or read receipt.

Use `j` and `k` to highlight friends and see full names below the field. Tree folds do not hide anyone here. Try a 120 × 34 terminal for the larger sprites and skyline. On smaller screens the sprites shrink and selection pages through the fleet. Both endpoints must be on screen to see a connecting line.

Outside, only agents with a Running invocation move. Recently idle agents sleep in place. The cave holds agents idle for at least 30 minutes and, when shown, suspended agents. Grove reads `status.lastRunAt` on the Agent. The operator records the latest run status update time, falling back to run creation time. Agents without recorded runs get 30 minutes from creation. An active run brings an unsuspended agent outside on the next refresh. While either chat sidebar is open, the view follows that agent between the cave and field and keeps it selected. Closing chat leaves you in the current view. This display rule leaves scheduling and permissions unchanged. Tree and Runs include idle agents. The numbered list on the right follows the same ordering, folds and selection as the active view. Shortcuts are grouped at the left of the bottom bar and follow keyboard focus.

## Human messaging

While chat is open, animated dots over the agent stay visible through the wait, including wake-up. Main matches replies to your latest message and restores the wait from history when reopened. The sidebar shows elapsed time and reports startup, cleanup or unknown status when the current run is in one of those phases. If the agent never replies, the wait stays visible until you start fresh or send another message. An envelope marks a recent reply to a human. Live Codex chat follows the thread’s busy status.

Both chat modes show a framed, blinking portrait at the upper right when space permits. The portrait inherits the field avatar’s color, expression and headpiece. Agents can use `agents.get_self` to inspect both looks and `agents.update_avatar` to set named features. For example, `{"color":"mint","headpiece":"ears"}` changes the small avatar and `{"view":"portrait","expression":"cat"}` overrides only the portrait expression. Use `{"view":"portrait","reset":true}` to restore inheritance. Resetting the avatar restores UID defaults and preserves portrait overrides.

In Main, press **Ctrl+N** and then **Enter** to start fresh with the selected agent. **Esc** cancels. Confirmation clears the draft and starts a new conversation on your next send. The operator retains previous messages, isolates late replies and leaves other people’s conversations, external chat bridges and the agent’s memory intact. A pending delivery must finish first. Ctrl+U clears just your draft.

Open your Main conversation with `m`. Persistent chat agents keep a dedicated Codex thread for each human, separate from external chat bridges. A message steers an active turn or starts the next turn on that thread. Grove fetches new messages on SSE notifications and catches up after reconnecting. Enter sends to the selected UID. Opening a mailbox reads that conversation and acknowledges incoming messages. Sending queues an ordinary inbox wake for an eligible idle agent, including one in the cave. Suspended agents stay read-only. An agent must use its reply tool for an answer to appear. Check history before resending after an interrupted submission.

Grove keeps the private key and enrollment bundle under `$XDG_CONFIG_HOME/grove` or `~/.config/grove`. Devices using Kubernetes transport need permission to list pods and port-forward in the operator namespace. For the first administrator see [bootstrap](../README.md#identity).

1. On the new device run `grove identity init --username USER`. Share the request ID with the approver over a trusted channel. The ID identifies the signed request. It expires after 24 hours.
2. For a new account an administrator runs `grove users pending` and `grove users approve ID`. For another device on an existing account use `grove identity requests` and `grove identity approve ID` on an enrolled device belonging to the same user. Verify the username and exact request ID before approval. Use `reject` to decline.
3. On the requesting device run `grove identity status` to collect the certificate. The private key stays on this device.

Use `grove identity devices`, `grove identity revoke FINGERPRINT`, `grove identity history` and `grove identity renew`. Renew before the 90-day certificate expires. If a reply is interrupted, use `status` to recover the issued certificate. Keep a second device enrolled. Administrators can use `grove users list`, `grove users suspend USER`, `grove users resume USER` and `grove users audit`. History shows the latest 500 events.

## Chat backends

The sidebar uses the same [viewport](src/chat/viewport.rs) for the Grove mailbox (`m`) and live Codex (`M`). Each is a built-in Rust plugin compiled into the CLI. The mailbox owns the persistent Main conversation and can wake an agent. Live Codex attaches to a running agent. Their histories remain separate.

To add a backend, implement [Backend](src/chat.rs) in a module under `src/chat/` and register a session factory with the CLI. Declare support for creating, switching and resetting threads independently. The worker receives read and send actions, publishes thread snapshots with attributed messages, and signals changes to the selected thread. Confirm sends only after receiving a receipt. The viewport keeps drafts, selection, scrolling and activity indicators local. Closing the viewport closes the command channel.

The [Codex plugin](src/chat/codex/mod.rs) attaches to the selected loaded thread and refreshes its history on turn, message and thread status notifications. An event during a read requests a follow-up snapshot. The [connection](src/chat/codex/attach.rs) handles transport and attribution for both the sidebar and native TUI.

## Live Codex chat

Select an agent with a Codex app-server and press `M`. Grove can wake a sleeping agent. Chat opens on the right of the animated field. The header identifies the loaded Codex thread. When the server has no loaded threads, the first send creates one. Use Tab with an empty draft to cycle threads, Page Up and Page Down to scroll, Ctrl-U to clear the draft and Enter to start a turn on an idle thread. Esc closes chat and returns control to the field. Only user and agent text appears in the transcript. For ephemeral threads Codex exposes status without history, so Grove displays the status and keeps the sidebar read-only. A lost submission receipt requires checking history before retrying.

Grove allows 110 seconds for startup. HTTP 502, 503 and 504 responses and unexpected WebSocket transport drops get up to eight retries with jittered exponential backoff capped at four seconds. The sidebar and `--check-chat` include initialization and the loaded-thread listing in this window. The native Codex TUI takes over after the WebSocket upgrade. Grove stops on access denial or a lost gateway admission reply. It never retries thread creation or a turn.

Direct chat grants shell-level sandbox access. The enrolled device requests an app service token and connects through the Grove gateway. For Kubernetes transport, grant its Kubernetes identity read access to ConfigMap `grove-gateway` in addition to the transport role. See [service selection, key rotation and revocation](../docs/wake-gateway.md).

Use `grove --check-chat assistant` to check an existing thread without sending input or printing conversation text. Opening a direct session can wake the agent.

### Native Codex TUI

Use `grove connect AGENT --service NAME` for a raw bidirectional stream on stdin and stdout. The optional multiplayer plugin uses that same transport for [one-time SSH host key setup](../codex-proxy/README.md#desktop-over-ssh). On Unix, run `grove plugin mpai ssh-trust AGENT` to pin the key through OpenSSH. Use `grove plugin mpai ssh-fingerprint AGENT` for a SHA256 fingerprint or add `--known-hosts` for the OpenSSH entry.

Run `grove --codex assistant` to start the installed Codex CLI against the agent. Use `grove --identity alice --codex AGENT` to select the named route. Grove opens a private Unix socket in a temporary directory, accepts one native client and relays WebSocket messages for that session. A named direct session adds the profile name to each new turn as a separate text item. Unnamed sessions forward the original input. A proxy connection gets its identity and provider assignment from the plugin. You can also connect the CLI to a [published proxy endpoint](../codex-proxy/README.md#connecting-and-sharing) without Grove.

### Named live chat identities

Use `grove --identity alice` or set `GROVE_IDENTITY=alice`. The flag takes precedence. This selects routes for **M**, `--codex` and `--check-chat`. The **m** mailbox uses the active Grove session or enrolled device.

Create `$XDG_CONFIG_HOME/grove/identities/alice.json` (normally `~/.config/grove/identities/alice.json`). Replace the example keys with agent UIDs from the authenticated fleet request in [human access](../docs/access.md).

```json
{
  "context": "default",
  "namespace": "grove",
  "agents": {
    "DIRECT_AGENT_UID": {"via": "direct"},
    "SHARED_AGENT_UID": {
      "via": "proxy",
      "companion": "multiplayer",
      "serverName": "proxy.example.org",
      "caFile": "/home/alice/.config/grove/proxy-ca.pem"
    }
  }
}
```

- **Direct** uses a Grove session or enrolled certificate to obtain a gateway token and connects over the selected transport. The sidebar and native TUI add the profile name as a display label. It provides no proof of identity and has no effect on inference credentials. Without a profile, direct messages have no added label.
- **Proxy** uses the selected service on the Grove gateway. Choose a grant from an enrolled device or supply an existing grant via the configured `tokenEnv`. The authenticated subject determines attribution.
- A named profile must match the context, namespace and agent UID. Proxy failures never fall back to direct access. Profile routing controls this client only. Use Kubernetes RBAC to restrict pod discovery and port-forward access.

To test a proxy route, run `grove --identity alice --check-chat AGENT`. This lists loaded threads and checks their history where available without creating a thread or submitting a turn.

## Message activity

In Kubernetes mode Grove resolves the ready operator through EndpointSlices and opens a Kubernetes pod port-forward. No local listener is needed. Authenticated clients use a session or device certificate for the [fleet SSE stream](../agent-operator/README.md#live-observations). On disconnect the TUI clears the authorized rows and reconnects for a fresh snapshot. It never falls back to the administrative event stream after an authentication error.

The administrative viewer uses the operator's loopback event API on port 9099. A run start or finish requests a new Kubernetes snapshot in this mode. Both modes use `message.sent` to display activity. Main skips redundant reads for messages already present in its displayed history. In Tree, the MAIL column shows up to three recent directed links. A diamond travels from the sender dot to the recipient arrow. Avatars react and the links fade after five seconds. Repeated messages in one direction restart that route. The header names the latest pair when both agents are known, even when one row is hidden. A pulse represents a committed send or reply. It says nothing about when the recipient reads it.

Grove reconnects after five seconds and drops stale connections after 45 seconds without data or heartbeats. Reconnection resumes live observations. Messages during gaps and bursts beyond the bounded display queue may be missed.

### Opening a specific conversation

Use `grove --chat AGENT --thread new` for an empty live sidebar or `grove --chat AGENT --thread UUID` to focus one loaded thread. The sidebar creates a new thread on first send. The same thread flags work with `--codex AGENT` for the native TUI. Add `--model MODEL` to request a model at launch. The proxy applies the initiating user's provider assignment. See the [deployment test matrix](../e2e/README.md).

## Provision a trusted Grove user

For gateway users, follow [network enrollment](#connect-without-kubernetes). The following procedure provisions Kubernetes transport access. Use the intended namespace and local context on each machine. The new user needs a Kubernetes login from the cluster’s identity provider. The CLI binds that existing username. It never issues Kubernetes credentials.

On Alice’s device, create an offline request. The private key stays on her device. Repeating the command prints the same pending request.

```sh
grove --context default -n grove identity request --username alice > alice.request.json
```

Send the request to an enrolled Grove administrator. Verify the username, request fingerprint and Kubernetes subject with Alice over a trusted channel before running the following command. The administrator needs Kubernetes permission to manage Roles and RoleBindings in this namespace.

```sh
grove --context default -n grove users create alice \
  --request alice.request.json --kube-user alice@example.org
```

Workspace membership is a separate administrative action. Use a matching service role and the Kubernetes transport permissions for live chat. The transport role allows EndpointSlice discovery and namespace-wide pod port-forwarding. Grant [scoped roles](../docs/access.md) separately.

Alice collects her certificate, then uses the existing device commands.

```sh
grove identity status
grove identity devices
grove identity renew
```

Account approval, RBAC and workspace membership are separate writes, in that order. If the latter steps fail, inspect `grove users list` and retry `grove users rbac grant alice --kube-user alice@example.org` with the same optional workspace arguments. A different subject requires removing the old binding first.

An administrator can run `grove users disconnect alice` to close existing gateway streams and invalidate outstanding grants. Alice can still request fresh grants. See [gateway disconnects](../docs/wake-gateway.md#disconnect-a-user).

For offboarding, remove applicable group memberships and role bindings, run `grove users suspend alice` and `grove users rbac revoke alice --kube-user alice@example.org`, and remove her OpenShell membership at the gateway. Suspension alone leaves Kubernetes permissions in place. RBAC revocation removes only the matching Grove binding.
