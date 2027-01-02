// Browser storage is already partitioned by origin. Never use the rotating
// session token as a key or persist messages, input fields or server cursors.
import { views } from './navigation.js'

const id = (value) =>
  typeof value === 'string' && value.length > 0 && value.length <= 256 ? value : undefined
const offset = (value) => (Number.isFinite(value) && value >= 0 ? value : 0)

function preferences(value) {
  if (!views.includes(value?.view)) return
  return {
    view: value.view,
    uid: id(value.uid),
    runId: value.view === 'runs' ? id(value.runId) : undefined,
    folded: Array.isArray(value.folded) ? value.folded.filter(id) : [],
    show: value.show === true,
    cave: value.cave === true,
    inspect: value.inspect === true,
    mailbox: value.mailbox === true,
    top: offset(value.top),
    detailTop: offset(value.detailTop),
    wallLeft: offset(value.wallLeft),
  }
}

export function navigationStore(user, storage = () => window.localStorage) {
  if (!user) return
  const key = 'grove.navigation.v1:' + user
  let previous
  return {
    load() {
      try {
        const raw = storage().getItem(key)
        return preferences(JSON.parse(raw))
      } catch {
        return undefined
      }
    },
    save(state) {
      const next = JSON.stringify(preferences(state))
      if (!next || next === previous) return
      try {
        storage().setItem(key, next)
        previous = next
      } catch {
        // Storage may be blocked or full. Navigation still works in memory.
      }
    },
  }
}
