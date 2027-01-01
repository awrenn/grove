---
name: grove-add-ssh-key
description: Add a public SSH key to the current user's existing Grove account and verify its registration without replacing credentials.
---

Use the user's signed-in Grove CLI and confirmed gateway. If needed set `GROVE_GATEWAY` to the hostname and optional port, without https://. Stop if the active account is uncertain. Use the user-selected OpenSSH public key file only. Never read the private key or request a secret in chat.

1. Run `ssh-keygen -lf PATH.pub -E sha256` to get the public fingerprint. Use the real file path throughout.
2. Run `grove credentials list`. Look for an SSH entry with matching `identifier`, `revoked` null and `expires` either 0 (no expiry) or a future Unix time. If active, report it and stop. If authentication fails, ask the user to sign in by their existing method.
3. Run `grove credentials add ssh PATH.pub` once. Omit `--user` to target the signed-in account. Do not replace or revoke any credentials.
4. Run `grove credentials list` again. Check the new ID and fingerprint. Report only the fingerprint and registration status. If the add response was lost, check the list before retrying.
5. A separate sign-in test changes the cached session. Only if requested, with the matching key loaded in ssh-agent, run `grove login ssh PATH.pub`. Registration alone does not prove the user can sign in.
