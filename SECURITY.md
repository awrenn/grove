# Reporting security issues

Please report security issues privately. If the repository's Security tab offers **Report a vulnerability**, use that form. Otherwise ask a maintainer for a private contact channel without disclosing details in a public issue.

Include the affected revision, relevant configuration with secrets removed, the expected behavior and the observed impact. Use synthetic data. Never attach live credentials, kubeconfigs, raw agent homes or private conversations.

## Deployment boundaries

- Treat an agent's app-server connection as shell access. Limit grants and access to companion services accordingly.
- Use a cluster that enforces NetworkPolicy. Keep the operator and internal Gitea traffic on trusted networks. Review [workload authentication](README.md#optional-workload-authentication) before connecting custom containers.
- The gateway's [public skills and optional downloads](docs/wake-gateway.md#public-onboarding) are intentionally readable without enrollment. Publish only reviewed public content.
- Keep backup recovery keys separate from the cluster. See [backup and recovery](docs/backups.md).
