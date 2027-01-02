// Decisions about identity and selection operate on the current, authorized fleet.
// A display name is never sufficient to restore a selection or open a mailbox.
import { hidden } from './model.js'

// A blocked or stale Wasm asset must not prevent login. In that case
// keep exact selections and fall back to the first visible row.
let policy
export async function loadNavigation(bytes) {
  const { instance } = await WebAssembly.instantiate(bytes)
  if (
    typeof instance.exports.choose_row !== 'function' ||
    typeof instance.exports.restore_cave !== 'function'
  )
    throw Error('Invalid navigation module')
  policy = instance.exports
}

export const views = ['tree', 'runs', 'field']

export function restoreField(saved, agents, sleeping) {
  const agent = agents.get(saved.uid)
  const visible = !!agent && (saved.show || !hidden(agent))
  return policy
    ? !!policy.restore_cave(saved.cave, visible, visible && sleeping(agent))
    : saved.cave
}

export function visibleRows(fleet, { view, show, folded, query, cave }, now) {
  if (view === 'runs') {
    const runs = new Map(fleet.archive.map((run) => [run.uid, run]))
    for (const [uid, run] of fleet.runs) runs.set(uid, run)
    const rows = []
    for (const run of runs.values()) {
      const agent = fleet.agents.get(run.agent)
      if (!agent || (!show && hidden(agent))) continue
      if (query && ![run.name, agent.name, run.phase].join(' ').toLowerCase().includes(query))
        continue
      rows.push({ agent, run })
    }
    rows.sort((a, b) => b.run.started.localeCompare(a.run.started))
    return { rows }
  }
  if (view === 'tree') return { rows: fleet.tree(folded, show, query) }
  let deadline = Infinity
  const rows = fleet.tree(new Set(), show, query).filter(({ agent }) => {
    const at = fleet.sleepAt(agent)
    if (at > now) deadline = Math.min(deadline, at)
    return now >= at === cave
  })
  return { rows, deadline }
}

export function selection(rows, view, uid, runId) {
  const exact = rows.findIndex(
    (r) => r.agent.uid === uid && (view !== 'runs' || r.run.uid === runId)
  )
  if (!policy) return rows[exact] || rows[0]
  const same = exact < 0 && view === 'runs' ? rows.findIndex((r) => r.agent.uid === uid) : -1
  // JS findIndex's -1 crosses the unsigned wasm32 ABI as an out-of-range index.
  return rows[policy.choose_row(rows.length, exact, same)]
}

export function resume(saved, row) {
  if (!row || row.agent.uid !== saved.uid) return {}
  return {
    inspect: saved.inspect,
    mailbox: saved.mailbox && !hidden(row.agent),
    detailTop: row.run?.uid === saved.runId ? saved.detailTop : 0,
  }
}
