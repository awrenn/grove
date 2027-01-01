# Source-only alpha release

Grove ships as source. Users build the CLI and container images from the reviewed revision. The source tree includes the Helm chart, the pinned [OpenShell chart and license](../chart/licenses/README.md), and the optional Codex harness example.

## Review a candidate

1. Record the full commit ID. Verify the [CI workflow](../.github/workflows/ci.yml) succeeded on that exact commit, including the Verus checks, CLI enrollment and example harness.
2. Follow the [local checks](../CONTRIBUTING.md#local-checks). Run `make check-package` to check the bundled dependency and render the standalone example offline.
3. Review the files and history visible on all public branches and tags. Keep deployment details in the deployment repository. Check the MIT license, third-party notices, documentation links and [private reporting instructions](../SECURITY.md).

## Rehearse installation

Start with a clean checkout on a workstation with no Grove configuration. Follow the [quickstart](quickstart.md) on a disposable cluster with its own storage, DNS and kubeconfig. Build the images and CLI from the same commit. Record the cluster version, architecture, model endpoint type, installation time and any manual corrections.

Enroll the first administrator, run the example once, check the returned agent and run IDs and confirm the answer. Use a synthetic inference service for a transport check and label that result separately from a real model test. If advertising multiplayer, run the [client matrix](../e2e/README.md) with two test users and synthetic provider credentials. Record any skipped cases.

Remove the test cluster, temporary client identities, test data and locally built test images. Check that cleanup left other environments intact.

## Publish after approval

Confirm the release points to the reviewed commit. Publish the source and release notes including prerequisites, known limitations and test results. Leave binary assets, container images and packaged charts out of the public release. Once the repository is public, enable [private vulnerability reporting](https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/configuring-private-vulnerability-reporting-for-a-repository) in GitHub. Confirm that a signed-in reader without write access can open the report form. Verify that an unauthenticated reader can obtain the source and follow the quickstart.

The manual [artifact rehearsal](../.github/workflows/alpha.yml) is optional for maintainers. It does not publish a release.
