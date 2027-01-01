---
name: grove-codex-desktop
description: Connect Codex Desktop to a persistent Grove agent through its multiplayer SSH service using a pinned host key.
---

Confirm the agent has an SSH-enabled multiplayer companion, a persistent host key and a service grant for this user. A direct Codex endpoint alone cannot provide this SSH connection. Grove must be installed and signed in on the Desktop host. Configure its gateway in ~/.grove/config so Desktop can find it. Use the actual agent name in place of AGENT throughout. The example service is multiplayer.

1. Run `grove plugin mpai ssh-fingerprint AGENT --service multiplayer`. Compare with the administrator's expected fingerprint when supplied. Stop on a mismatch. This identifies the server independently of the user's SSH login key.
2. On Unix, with permission to update known_hosts, run `grove plugin mpai ssh-trust AGENT --service multiplayer`. Else use `grove plugin mpai ssh-fingerprint AGENT --service multiplayer --known-hosts` to obtain the verified entry for the user's OpenSSH known_hosts. Do not replace conflicting pins or disable host checks.
3. Choose an unused SSH alias. With permission, add this block to ~/.ssh/config before broad defaults. Preserve other entries. Use an absolute path to grove if Desktop's PATH differs. Validate the agent name as a simple DNS label before inserting it.

```sshconfig
Host grove-AGENT
    HostName AGENT.grove.invalid
    User grove
    ProxyCommand grove connect AGENT --service multiplayer
    ConnectTimeout 120
    StrictHostKeyChecking yes
    IdentityAgent none
    IdentityFile none
    IdentitiesOnly yes
    ForwardAgent no
    ClearAllForwardings yes
    ControlMaster no
    ControlPath none
    BatchMode yes
```

4. Run `ssh grove-AGENT codex --version`. This service only speaks the supported Codex SSH operations. Do not test with a shell.
5. In Codex Desktop enable the SSH alias and select the remote agent workspace. Report version-check success separately from a verified Desktop connection. If the GUI is inaccessible, leave that last check for the user.
