# Contributing to Grove

Start with a small change and a test that fails without it. Keep deployment-specific hosts, credentials, workloads and benchmark identifiers outside the repository. Use synthetic names in fixtures. See [engineering rules](AGENTS.md) for per-agent scope and [review checks](tests/README.md) for test boundaries.

## Local checks

Use Linux with Landlock enabled, Linux userspace headers including `linux/landlock.h`, Rust 1.92 with Clippy, Helm 3.19.4, Python 3.12 with PyYAML, a C compiler, pkg-config and OpenSSL development headers. Run from the repository root.

```sh
make lint
make test
make check-package
make verify
```

The proof scripts fetch pinned Verus and Z3 artifacts and use an isolated Rust toolchain on Linux x86-64. Explain changes to proof assumptions in the pull request. See [operator notes](agent-operator/README.md) for coverage.

The [CI workflow](.github/workflows/ci.yml) also tests the local gateway with a real CLI and runs the [Codex harness tests](examples/codex/README.md) in Docker. Use the [deployment tests](e2e/README.md) only on an authorized disposable cluster. Report what you actually ran and any skipped checks. Remove private identifiers from logs and screenshots.

Document user-visible changes alongside the code. Describe any change to permissions, data persistence or compatibility explicitly. For sensitive reports see [SECURITY.md](SECURITY.md).

See the [source release checklist](docs/release.md) for the independent installation trial.
