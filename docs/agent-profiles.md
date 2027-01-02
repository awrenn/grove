# Agent profiles and environment hints

An AgentProfile is a namespace-scoped bundle of named grants, prohibitions and
environment notes. Grant write access to these resources only to trusted
administrators. Changing one profile can authorize new capabilities for every
agent that includes it. The controller only needs get, list and watch access.

This example creates one profile and adds a hint on the consuming Agent.

```yaml
apiVersion: agents.grove/v1alpha1
kind: AgentProfile
metadata:
  name: communicator
spec:
  allow:
    capabilities: [message.send, directory.publish]
  disallow:
    capabilities: [agents.manageAll]
  hints:
    - title: Directory
      text: Publish a short description of your responsibilities.
---
apiVersion: agents.grove/v1alpha1
kind: Agent
metadata:
  name: reviewer
spec:
  definition:
    instructions: Review the supplied change.
    profiles: [communicator]
    hints:
      - title: Workspace
        text: Keep temporary builds in /tmp.
```

Apply the updated CRDs before upgrading the controller. Helm can own these
resources through `operator.agentProfiles`, a map from profile name to spec.
The existing `operator.profiles` map continues to define names for literal
capability lists. Names in the deployment map take precedence over CR names.
Helm rejects collisions for profiles it creates.

Grove ships with an empty profile catalog. When upgrading from a release with
compiled profiles, supply every name referenced by existing agents in the same
release as the new controller. Older controllers reject those names in the
deployment map. Shepherd has explicit bootstrap capabilities so a fresh
installation works with an empty catalog.

Agents accept the same `profiles`, `allow.capabilities`, `disallow.capabilities`
and `hints` fields in `spec.definition`. Existing `capabilities` entries count
as grants. Any capability both allowed and disallowed makes the configuration
invalid, even when the capability is currently revoked. Revocation remains a
separate runtime control. Unknown references, cycles and conflicting texts for
the same title also prevent a new launch. Identical hints are deduplicated and
sorted by title. Titles are single-line strings up to 160 bytes and text is
limited to 8192 bytes. The resolved list supports 64 hints and 32768 total bytes.

Each revision pins the resolved hints, disallowed names, capabilities and
effective sandbox policies. A profile edit affects the next execution.
The launch response includes `hints` as an array of title/text objects. Hints
grant nothing and must contain no credentials. The harness chooses how to
present them. When an agent delegates a mutable profile, Grove stores the
approved expansion on its child to prevent future edits from bypassing the
delegation check.

## Network grants

An administrator can attach one OpenShell HTTPS endpoint to a custom
capability in the deployment catalog. Use an exact host, specific executables,
and the minimum set of paths and HTTP methods.

```yaml
operator:
  capabilities:
    docs.read:
      network:
        host: docs.example.org
        binaries: [/usr/bin/curl]
        rules:
          - {method: GET, path: "/reference/**"}
```

Request `docs.read` in a profile or directly in the agent's capability list.
Only the agent sandbox receives the rule. Tools, provider credentials and
deployment-wide routing retain their own policies. Administrators control the
destination list and must review DNS destinations and redirects. Network rules
remain in an existing sandbox until it is replaced. Suspend or cycle the agent
to withdraw access immediately.

The controller tracks reverse links for nested profiles and their agent
consumers. An edit queues dependent agents, including those waiting for a
missing profile. Work grows with the affected subtree. A profile shared by
every agent necessarily touches the whole fleet. Full profile snapshots are
used for initialization and watch recovery.
