#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
export GROVE_PASSKEY_ORIGIN="https://localhost:$port"
export GROVE_TEST_LOGIN_SCRIPT="$PWD/passkeys.py"
exec ./local-gateway.sh
