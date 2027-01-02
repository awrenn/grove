#!/usr/bin/env bash
# Local Linux x86_64 proof toolchain, pinned to the vstd used by Anvil's crate.
set -euo pipefail
cd "$(dirname "$0")"
[[ $(uname -sm) == "Linux x86_64" ]] || { echo 'Use the matching native Verus release on this platform.' >&2; exit 1; }
export RUSTUP_HOME="$PWD/target/rustup" RUSTUP_TOOLCHAIN=1.100.0
export PATH="$PWD/target/pin/verus-x86-linux:$PATH" VERUS_Z3_PATH="$PWD/target/z3"
mkdir -p target
if ! rustup which rustc >/dev/null 2>&1; then
    rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --no-self-update
fi
fetch() {
    if [[ ! -f $1 ]]; then
        curl --fail --silent --show-error --location --retry 3 "$2" -o "$1.part"
        mv "$1.part" "$1"
    fi
    echo "$3  $1" | sha256sum -c -
}
version=0.2026.11.29.f823b28
fetch target/pin.zip "https://github.com/verus-lang/verus/releases/download/release/$version/verus-$version-x86-linux.zip" \
    1cb9ec46bb68674a46697f1abb50b2471eda7bd91604cc5fca616821678acb16
unzip -qo target/pin.zip -d target/pin
# Use just the native solver from the portable Linux distribution.
fetch target/z3.zip https://files.pythonhosted.org/packages/f6/e6/98741b086b6e01630a55db1fbda596949f738204aac14ef35e64a9526ccb/z3_solver-4.16.0.0-py3-none-manylinux_2_27_x86_64.whl \
    afae2551f795670f0522cfce82132d129c408a2694adff71eb01ba0f2ece44f9
unzip -p target/z3.zip '*/bin/z3' > "$VERUS_Z3_PATH"
chmod +x "$VERUS_Z3_PATH"
cargo verus verify --locked --lib
verus --crate-type lib --edition=2024 ../agent-tui/src/ui/navigation.rs
(cd ../grove-init && cargo verus verify --locked --lib)
