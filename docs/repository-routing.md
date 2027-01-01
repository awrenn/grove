# Private agent memory

Each agent owns one home PVC. Its agent and tools pods run on the same node
so the volume can use ReadWriteOnce. A preallocated claim also holds one
agent. The operator does not mount homes. Gitea uses independent storage.

| Subdirectory | Agent | Core tools |
| --- | --- | --- |
| `private/` | Writable at `/sandbox/data` | No mount |
| `memory/` | Read-only at `/sandbox/data/memory` | Writable |
| `history/` | No mount | Bare Git repository at `/history` |
| `audit-core/` | No mount | MCP execution journal at `/audit` |
| `audit-site/` | No mount | No mount |

An additional server with `audit: true` mounts its own journal at `/audit`.
[Audit delivery](contracts.md#tool-history) is independent of memory routing.

The tools server commits locally. A background worker pushes the latest
commit to a private repository derived from the agent UID. OpenShell limits
the Git helper to that repository. Each agent has a pinned Gitea endpoint.
A failed push retries with backoff. A stopped worker resumes on the next
tools launch. A published snapshot can therefore lag local writes, especially
when a short run stops before publication. Diverging remote history requires
operator review. The worker never force pushes.

## Choose a mirror server

The default Gitea host also serves the shared directory. Each extra server
uses separate writer and reader Secrets. Configure the same reader login on
each host and distinct passwords. A writer needs private repository creation
and collaborator management on its repositories.

```yaml
gitea:
  capacity: 100
  servers:
    west:
      scheme: https
      host: git.example.org
      port: 443
      writer: archive-writer
      secret: west-writer
      readerSecret: west-reader
      capacity: 100
  assignments:
    "00000000-0000-4000-8000-000000000001": west
```

The operator reserves placement by agent UID in SQLite and reports it in
`status.memoryServer`. A new agent uses its explicit assignment or the
least occupied eligible server. Zero capacity drains new assignments.
Reservations survive retirement. Back up the database with the mirrors.
Changing the assignment map preserves current placements. Removing or
changing the endpoint of a pinned server requires a planned data move.

## Read published memory

On a new bundled installation set `gitea.reader.enabled=true` to create a
dedicated reader. For external Gitea, provision a non-admin account and set
`gitea.reader.useExistingSecret=true`, `gitea.reader.username` and
`gitea.reader.secret`. The Secret contains `username` and `password`.
Use an existing Secret when adding a reader to retained Gitea storage.
The mirror controller grants that account read access on repository
enrollment. The operator can read all enrolled mirrors with this account.
Disabling the mount does not revoke existing Gitea permissions.

Without the reader, published reads and snapshot seeds are unavailable.
Local edits and explicit Markdown seeds still work.

* `memory.readDescendants` permits `read_agent_memory` for a current descendant.
* `memory.cloneDescendants` permits a creator to copy a current descendant's
  published documents into a new child. It also needs creation authority.
  The creator can copy its own published documents using `source: "self"`.
* Delegation of either capability requires the corresponding grant and
  delegation authority. Each recipient is limited to its own subtree.
  Grant clone only to someone trusted to read the copied content.

For `read_agent_memory`, use `target` for the source UID. For an unnamed,
non-temporary child, use this selection as the creation request’s `memory` field.

```json
{"source":"<agent-uid>","revision":"latest","paths":["notes/","SUMMARY.md"]}
```

The operator checks current owner UIDs before and after fetching the commit.
It never wakes the source. Reparenting changes access to future requests.
A completed copy stays independent. Omit paths to select all eligible
Markdown or select up to 128 files and directory prefixes. Task-private files
are excluded. The serialized document map must fit in 512 KiB. Pin a full
lowercase commit ID to request a particular published revision. A seed
supplies content only. No credentials or grants transfer with it.
