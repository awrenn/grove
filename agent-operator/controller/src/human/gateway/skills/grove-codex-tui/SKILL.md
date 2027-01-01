---
name: grove-codex-tui
description: Connect the native Codex terminal UI on Unix to a persistent Grove Codex agent and verify the remote connection.
---

Ask for the exact agent name and any named Grove route. Use the user's authenticated Grove configuration. Their account needs the selected service grant. Native launch requires Unix sockets, an interactive terminal and the local Codex CLI. On native Windows use the Desktop workflow if multiplayer SSH is available.

1. Check `grove --help` and `codex --version`. Substitute the real name for AGENT. If a named route was provided, put `--identity PROFILE` immediately after `grove` in both commands. Preserve the selected gateway.
2. Run `grove --check-chat AGENT`. This may wake the persistent agent. A successful connection with zero loaded threads is valid. Stop on denial or a mismatched route. Do not print private chat content.
3. In the user's interactive terminal run `grove --codex AGENT`. To select a specific existing thread, append `--thread UUID`. Use `--thread new` only when requested. Avoid opening a separate local Codex session.
4. Confirm the remote TUI opened. If no interactive terminal is available, report the connection check separately and give the exact launch command to the user. Do not send a test prompt unless requested.
