---
name: grove-download
description: Download, verify and install the Grove CLI from a trusted Grove gateway on Linux, macOS or Windows. No sign-in is needed.
---

Use the HTTPS gateway origin confirmed by the user, including a custom port. Keep certificate verification enabled. The catalog is public. Never send a token.

1. Fetch `/downloads/index.json` from that origin. A 404 means downloads are unavailable. Ask the administrator for an artifact if necessary.
2. Match the OS and CPU to exactly one entry in `binaries`. On Unix use `uname -sm`. On Windows use `[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture`. Map x86_64, AMD64 or X64 to `x86_64`, and arm64 or aarch64 to `aarch64`. Append `-unknown-linux-musl`, `-apple-darwin` or `-pc-windows-msvc` to form the Rust target. Stop if missing.
3. Download that entry's relative `url` from the same HTTPS origin into a new temporary directory. Do not run it yet. Check the byte count against `size` and compare its SHA-256 hex digest with `sha256`, ignoring letter case. Use `sha256sum` on Linux, `shasum -a 256` on macOS or `Get-FileHash -Algorithm SHA256` on Windows. Stop on any mismatch. This checks the transfer and depends on trusting the gateway.
4. Install as `grove` in the user's chosen directory, for example `install -Dm755 FILE "$HOME/.local/bin/grove"` on Linux. On macOS create the directory first and use `install -m 755`. On Windows copy as `grove.exe` to a user-owned directory. Respect the user's overwrite policy and OS signing prompts.
5. Run the installed executable by its full path with `--help`. Report the path, target and verified checksum. Check whether the bare command resolves to the same executable before recommending it. Do not change shell startup files without permission.
