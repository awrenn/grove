export const hidden = (a) => ['Suspended', 'Retiring', 'Retired'].includes(a.state)
export const active = (r) =>
  !['Succeeded', 'Cancelled', 'Failed', 'Lost', 'Rejected'].includes(r.phase)

export class Fleet {
  agents = new Map()
  runs = new Map()
  schedules = new Map()
  byOwner = new Map()
  archive = []
  owned(uid, kind) {
    return [...(this.byOwner.get(uid)?.values() || [])].filter((item) => item.kind === kind)
  }
  busy(agent) {
    return this.owned(agent.uid, 'run').some(active)
  }
  sleepAt(agent) {
    if (hidden(agent)) return -Infinity
    if (!agent.created || this.busy(agent)) return Infinity
    return (Math.max(agent.created, agent.last_run || 0) + 1800) * 1000
  }
  phase(agent, now) {
    if (hidden(agent)) return agent.state
    if (this.busy(agent)) return 'Running'
    return now >= this.sleepAt(agent) ? 'Sleeping' : agent.state
  }
  unindex(id) {
    const old = this.runs.get(id) || this.schedules.get(id)
    if (old) {
      const group = this.byOwner.get(old.agent)
      group.delete(id)
      if (!group.size) this.byOwner.delete(old.agent)
    }
    return old?.agent
  }
  generation = 0
  apply({ updated = [], removed = [] }, snapshot = false) {
    const touched = new Set()
    if (snapshot) {
      this.byOwner.clear()
      this.agents.clear()
      this.runs.clear()
      this.schedules.clear()
    }
    if (snapshot || removed.some((id) => this.agents.has(id))) {
      this.generation++
      this.archive = []
    }
    for (const id of removed) {
      touched.add(this.agents.has(id) ? id : this.unindex(id))
      this.agents.delete(id)
      this.runs.delete(id)
      this.schedules.delete(id)
    }
    for (const item of updated) {
      const map = { agent: this.agents, run: this.runs, schedule: this.schedules }[item.kind]
      if (!map) continue
      if (item.kind !== 'agent') {
        const old = this.unindex(item.uid)
        if (old) touched.add(old)
        if (!this.byOwner.has(item.agent)) this.byOwner.set(item.agent, new Map())
        this.byOwner.get(item.agent).set(item.uid, item)
      }
      touched.add(item.kind === 'agent' ? item.uid : item.agent)
      map.set(item.uid, item)
    }
    return touched
  }
  tree(folded = new Set(), show = false, query = '') {
    const groups = new Map()
    const rows = [...this.agents.values()]
      .filter((a) => show || !hidden(a))
      .sort((a, b) => a.name.localeCompare(b.name))
    const ids = new Set(rows.map((a) => a.uid))
    for (const a of rows) {
      const key = ids.has(a.owner) ? a.owner : null
      if (!groups.has(key)) groups.set(key, [])
      groups.get(key).push(a)
    }
    const result = [],
      seen = new Set()
    function walk(root) {
      const stack = [[root, 0]]
      while (stack.length) {
        const [agent, depth] = stack.pop()
        if (seen.has(agent.uid)) continue
        seen.add(agent.uid)
        const children = groups.get(agent.uid) || []
        if (!query || agent.name.includes(query))
          result.push({ agent, depth: query ? 0 : depth, children: children.length })
        if (query || !folded.has(agent.uid)) {
          for (let i = children.length - 1; i >= 0; i--) stack.push([children[i], depth + 1])
        }
      }
    }
    for (const a of groups.get(null) || []) walk(a)
    return result
  }
}
export function mergePaper(current, original, suggestion) {
  const next = { ...current }
  for (const k of ['name', 'instructions', 'access', 'capabilities']) {
    if (current[k] !== original[k]) continue
    const v = suggestion[k]
    if (k === 'capabilities') {
      if (Array.isArray(v) && v.every((x) => typeof x === 'string')) next[k] = v.join(', ')
    } else if (
      typeof v === 'string' &&
      (k !== 'access' || ['user', 'operator', 'none'].includes(v))
    )
      next[k] = v
  }
  return next
}
export function confirmed(reply, name, agents) {
  const [title, id, owner] = reply.split('\n')[0].split(' · ')
  const child = agents.get(id)
  return title === 'Created ' + name && child?.name === name && !!owner && child.owner === owner
}
