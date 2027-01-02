#!/usr/bin/env bash
# Exercise both clients against the operator's in-memory enrollment fixture.
set -euo pipefail
cd "$(dirname "$0")/../.."
cargo build --locked --manifest-path agent-tui/Cargo.toml --bin grove
GROVE_TEST_CLI="${CARGO_TARGET_DIR:-$PWD/agent-tui/target}/debug/grove" \
GROVE_TEST_WEB="$PWD/agent-web/check-gateway.js" \
  cargo test --locked --manifest-path agent-operator/controller/Cargo.toml network_cli_enrollment -- --ignored
