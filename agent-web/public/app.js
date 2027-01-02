import { usePasskey, cliRequest } from './passkeys.js'
import { Fleet, hidden } from './model.js'
import { avatar, landscape } from './art.js'
import { openChat, openMailbox, interrupt, incoming } from './chat.js'

import {
  loadNavigation,
  restoreField,
  selection,
  resume,
  views,
  visibleRows,
} from './navigation.js'
import { navigationStore } from './preferences.js'

const $ = (q) => document.querySelector(q)
const icons = {
  tree: 'M10 3h4v4h-4zM12 7v5M5 16v-4h14v4M3 16h4v4H3zM17 16h4v4h-4z',
  runs: 'M3 12h5l3-8 3 16 3-8h4',
  field: 'M2 20 9 6l7 14H2ZM13 14l3-6 6 12h-6M5 5h.1',
  search: 'M20 20l-5-5M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0',
  eye: 'M2 12Q12-3 22 12Q12 27 2 12M15 12a3 3 0 1 1-6 0 3 3 0 1 1 6 0',
  refresh: 'M20 10a8 8 0 1 0-1 7M20 4v6h-6',
  chat: 'M3 4h18v13H9l-6 4zM7 10h.2M12 10h.2M17 10h.2',
  wand: 'M3 20 15 8l2 2L5 22zM6 2v6M3 5h6M19 14v6M16 17h6M19 2v4M17 4h4',
  send: 'M3 4l18 8-18 8 3-8zM6 12h15',
}
function icon(key) {
  const i = document.createElement('i')
  i.innerHTML =
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="' +
    icons[key] +
    '"/></svg>'
  return i
}
document.querySelectorAll('[data-icon]').forEach((i) => i.replaceWith(icon(i.dataset.icon)))
function el(tag, text = '', cls = '') {
  const n = document.createElement(tag)
  n.className = cls
  n.textContent = text
  return n
}
function button(label, action, cls = '', symbol) {
  const b = el('button', label, cls)
  b.onclick = action
  if (symbol) b.prepend(icon(symbol))
  return b
}
function portrait(a, large = false) {
  const c = el('canvas', '', 'avatar')
  avatar(c, a, large)
  return c
}
const fleet = new Fleet(),
  folded = new Set()
const mobile = matchMedia('(max-width:740px)')
const treeRows = new Map()
let passkeys = false
let sessionView = ''
let view = 'tree',
  uid,
  runId,
  show = false,
  cave = false,
  source,
  demo,
  online = false,
  rows = [],
  page = 0,
  pages = [''],
  pending = 0,
  retry,
  timer
const rowsBox = $('#rows'),
  main = $('main'),
  detail = $('#detail'),
  search = $('#search')
let store, restoring, saveTimer
let listTop = 0,
  wallLeft = 0

function position() {
  // Mobile hides the list while inspecting an agent. A hidden element
  // reports zero even if the user had scrolled before opening the panel.
  if (rowsBox.clientHeight) {
    listTop = rowsBox.scrollTop
    const wall = rowsBox.querySelector('.wall')
    if (wall) wallLeft = wall.scrollLeft
  }
}
function capture() {
  position()
  return {
    view,
    uid,
    runId,
    show,
    cave,
    folded: [...folded],
    inspect: mobile.matches && main.classList.contains('inspecting'),
    mailbox: !!uid && openMailbox() === uid,
    top: listTop,
    wallLeft,
    detailTop: detail.scrollTop,
  }
}
function saveNavigation() {
  clearTimeout(saveTimer)
  if (store && online && !restoring) store.save(capture())
}
function scheduleSave() {
  if (!store || restoring || !online) return
  clearTimeout(saveTimer)
  saveTimer = setTimeout(saveNavigation, 120)
}
window.addEventListener('pagehide', saveNavigation)
document.addEventListener('visibilitychange', () => {
  if (document.hidden) saveNavigation()
})
rowsBox.addEventListener('scroll', scheduleSave, true)
detail.addEventListener('scroll', scheduleSave)
$('#conversation').addEventListener('close', scheduleSave)

const toast = (text) => {
  $('#toast').textContent = text
  $('#toast').hidden = false
  clearTimeout(timer)
  timer = setTimeout(() => ($('#toast').hidden = true), 4500)
}
async function api(action, data = {}) {
  if (demo) return demo.request(action, data)
  const requestView = sessionView
  const response = await fetch('/api/' + action, {
    signal: action === 'mail' ? AbortSignal.timeout(30000) : undefined,
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Grove-View': sessionView },
    body: JSON.stringify(data),
  })
  const result = await response.json()
  if (response.status === 401 && requestView && requestView === sessionView) signIn(result.error)
  if (!response.ok) throw Object.assign(Error(result.error), { status: response.status })
  return result
}
function status(text, ok = false) {
  $('#connection').textContent = text
  $('#connection').classList.toggle('live', ok)
  online = ok
}
function clear(reconnecting = false) {
  clearTimeout(saveTimer)
  clearTimeout(wakeTimer)
  source?.close()
  if (!reconnecting) source = undefined
  clearTimeout(retry)
  pending++
  interrupt()
  $('#prompt').close()
  main.classList.remove('inspecting')
  fleet.apply({}, true)
  treeRows.clear()
  detail.replaceChildren()
  wallObserver.disconnect()
  rowsBox.replaceChildren()
  pages = ['']
  page = 0
  uid = runId = undefined
  rows = []
}
function signIn(message = '') {
  saveNavigation()
  store = restoring = undefined
  listTop = wallLeft = 0
  clear()
  main.hidden = true
  status('Signed out')
  $('#gate').hidden = false
  $('#profile').hidden = true
  $('#login').reset()
  $('#login output').textContent = message
  search.value = ''
  folded.clear()
  show = cave = false
  view = 'tree'
  sessionView = ''
  $('footer').hidden = $('nav').hidden = true
  landscape($('#gate canvas'))
}
$('#login').onsubmit = async (e) => {
  e.preventDefault()
  const submit = $('#login button[type=submit]')
  submit.disabled = true
  const key = $('#login input').value.trim()
  $('#login').reset()
  try {
    start(await api('login', { key }))
  } catch (err) {
    $('output').textContent = err.message
  } finally {
    submit.disabled = false
  }
}
function start({ user, view: session }) {
  sessionView = session || ''
  store = navigationStore(user)
  restoring = store?.load()
  if (restoring) {
    view = restoring.view
    show = restoring.show
    cave = restoring.cave
  }
  $('#gate').hidden = true
  $('footer').hidden = $('nav').hidden = main.hidden = false
  $('#profile').hidden = !!demo
  $('#profile').textContent = user || 'Account'
  $('#profile').title = 'Account and sign out'
  connect()
}
function connect() {
  clearTimeout(retry)
  source?.close()
  if (demo) return demo.subscribe(update)
  status('Connecting')
  const events = (source = new EventSource('/api/fleet?view=' + sessionView))
  for (const event of ['fleet.snapshot', 'fleet.changed', 'message.sent']) {
    events.addEventListener(event, (e) => {
      if (events !== source) return
      const data = JSON.parse(e.data)
      if (event === 'message.sent') {
        incoming(data)
        for (const id of [data.source, data.destination]) {
          const row = treeRows.get(id)
          if (row && !matchMedia('(prefers-reduced-motion: reduce)').matches)
            row.node.animate([{ backgroundColor: '#285957' }, { backgroundColor: 'transparent' }], {
              duration: 1300,
            })
        }
      } else update(data, event === 'fleet.snapshot')
    })
  }
  events.onerror = async () => {
    if (events !== source) return
    if (!restoring) {
      restoring = capture()
      store?.save(restoring)
    }
    // Keep the closed source as a generation guard while checking the session.
    clear(true)
    status('Reconnecting')
    rowsBox.append(el('p', 'Live feed unavailable. Retrying…', 'empty'))
    try {
      const current = await (await fetch('/api/session')).json()
      if (events === source && sessionView && current.view !== sessionView)
        return signIn('Your session ended or changed. Sign in again.')
    } catch {}
    if (events === source && sessionView) retry = setTimeout(connect, 5000)
  }
}
function update(change, snapshot = false) {
  status(demo ? 'Demo' : 'Live', true)
  const gen = fleet.generation
  // Keep ordinary run, schedule and status events local to the affected rows.
  const structure =
    snapshot ||
    change.removed?.some((id) => fleet.agents.has(id)) ||
    change.updated?.some((a) => {
      if (a.kind !== 'agent') return false
      const old = fleet.agents.get(a.uid)
      return !old || old.owner !== a.owner || old.name !== a.name || hidden(old) !== hidden(a)
    })
  const touched = fleet.apply(change, snapshot)
  if (snapshot && restoring) {
    folded.clear()
    for (const id of restoring.folded) if (fleet.agents.has(id)) folded.add(id)
    if (view === 'field')
      cave = restoreField(restoring, fleet.agents, (agent) => Date.now() >= fleet.sleepAt(agent))
    if (view !== 'runs') return render(restoring)
  }
  if (!structure && view === 'tree') {
    for (const id of touched) {
      const row = treeRows.get(id)
      if (!row) continue
      row.agent = fleet.agents.get(id)
      const a = row.agent
      const node = row.node
      avatar(node.querySelector('canvas'), a)
      node.querySelector('small').textContent =
        a.profiles?.join(' + ') || a.runtime || a.uid.slice(0, 8)
      node.querySelector('.dot').replaceWith(badge(fleet.phase(a, Date.now())))
      if (id === uid) details(row)
    }
    incoming(null)
    return
  }
  if (gen !== fleet.generation) {
    pages = ['']
    page = 0
    pending++
    if (view === 'runs') historyPage(0)
  }
  if (uid && !fleet.agents.has(uid)) {
    interrupt()
    $('#prompt').close()
    main.classList.remove('inspecting')
  }
  render()
  incoming(null)
}
async function historyPage(n) {
  if (!online || pages[n] === undefined) return
  const key = ++pending
  try {
    const result = await api('history', { cursor: pages[n] })
    if (key !== pending || view !== 'runs') return
    page = n
    fleet.archive = result.runs
    pages.length = n + 1
    if (result.continue) pages.push(result.continue)
    render(restoring)
  } catch (e) {
    if (key === pending) {
      if (restoring) render(restoring)
      toast(e.message)
    }
  }
}
function switchView(next) {
  if (!online) return
  restoring = undefined
  pending++
  main.classList.remove('inspecting')
  view = next
  search.value = ''
  rowsBox.scrollTop = 0
  if (view === 'runs') historyPage(0)
  render()
}
function stamp(t) {
  if (!t) return '—'
  const d = new Date(typeof t === 'number' ? t * 1000 : t)
  return isNaN(d)
    ? String(t)
    : d.toLocaleString(undefined, {
        month: 'short',
        day: 'numeric',
        hour: '2-digit',
        minute: '2-digit',
      })
}
function badge(text) {
  const color =
    {
      Running: 'green',
      Succeeded: 'green',
      Enabled: 'sky',
      Ready: 'sky',
      Suspended: 'yellow',
      Pending: 'yellow',
      Failed: 'red',
      Lost: 'red',
      Rejected: 'red',
    }[text] || ''
  return el('span', text, 'dot ' + color)
}
function select(row, inspect = true) {
  restoring = undefined
  position()
  uid = row.agent.uid
  runId = row.run?.uid
  if (inspect) main.classList.add('inspecting')
  rowsBox.querySelector('.selected')?.classList.remove('selected')
  row.node.classList.add('selected')
  row.node.scrollIntoView({ block: 'nearest' })
  details(row)
  detail.scrollTop = 0
  scheduleSave()
}
function fold(a, value = !folded.has(a.uid)) {
  if (value) folded.add(a.uid)
  else folded.delete(a.uid)
  render()
}
// Keep the visible drawings stable when fleet events rebuild the field.
function updateWall(wall) {
  const remaining = wall.scrollWidth - wall.clientWidth - wall.scrollLeft
  wall.previousElementSibling.hidden = wall.scrollLeft < 1
  wall.nextElementSibling.hidden = remaining < 1
}
const wallObserver = new ResizeObserver((entries) => {
  for (const { target } of entries) if (target.isConnected) updateWall(target)
})
function gallery(canvas, wall) {
  const scene = el('div', '', 'gallery')
  const arrow = (direction) => {
    const back = direction < 0
    const b = button(
      back ? '‹' : '›',
      () => {
        wall.scrollBy({ left: direction * wall.clientWidth })
      },
      'wall-arrow'
    )
    b.setAttribute('aria-label', back ? 'Previous drawings' : 'Next drawings')
    b.hidden = true
    return b
  }
  wall.setAttribute('role', 'group')
  wall.setAttribute('aria-label', 'Cave drawings')
  wall.onscroll = () => {
    if (wall.isConnected) updateWall(wall)
  }
  scene.append(canvas, arrow(-1), wall, arrow(1))
  return scene
}
let wakeTimer
function render(saved) {
  if (!online) return
  document
    .querySelectorAll('[data-view]')
    .forEach((b) => b.setAttribute('aria-current', b.dataset.view === view))
  const query = search.value.toLowerCase().trim()
  const field = view === 'field',
    history = view === 'runs'
  treeRows.clear()
  clearTimeout(wakeTimer)
  const visible = visibleRows(fleet, { view, show, folded, query, cave }, Date.now())
  rows = visible.rows
  if (Number.isFinite(visible.deadline))
    wakeTimer = setTimeout(
      () => render(),
      Math.min(2147483647, Math.max(1, visible.deadline - Date.now()))
    )
  $('#title').textContent = history
    ? 'Runs'
    : field
    ? cave
      ? 'Sleeping cave'
      : 'Field'
    : 'Agent tree'
  $('#count').textContent = rows.length
  $('#cave').hidden = !field
  $('#cave').textContent = cave ? 'Outside' : 'Cave'
  $('#filter').setAttribute('aria-pressed', show)
  $('#pages').hidden = !history
  $('#pages span').textContent = 'Page ' + (page + 1)
  $('#prev').disabled = !page
  $('#next').disabled = !pages[page + 1]
  search.placeholder = history ? 'Find a run or agent' : 'Find an agent'
  const selected = selection(rows, view, saved ? saved.uid : uid, saved ? saved.runId : runId)
  const frag = document.createDocumentFragment()
  let box = frag
  if (!saved) position()
  const wallOffset = saved ? saved.wallLeft : wallLeft
  wallObserver.disconnect()
  rowsBox.className = field ? (cave ? 'field cave' : 'field') : ''
  if (field) {
    const canvas = el('canvas', '', 'scenery')
    landscape(canvas, cave)
    box = el('div', '', 'meadow')
    frag.append(canvas)
    if (cave) {
      const wall = el('div', '', 'wall')
      for (const agent of fleet.agents.values()) {
        if (!show && hidden(agent)) continue
        for (const [name, art] of Object.entries(agent.doodles || {})) {
          const picture = el('canvas')
          picture.width = 14
          picture.height = 10
          const ctx = picture.getContext('2d')
          ctx.fillStyle = '#f7e6c0'
          ctx.fillRect(0, 0, 14, 10)
          const lines = art.split('/')
          lines.forEach((line, y) =>
            [...line].forEach((pixel, x) => {
              const pigment = {
                '#': '#352840',
                r: '#cf3b4a',
                g: '#239469',
                b: '#3766bf',
                y: '#f2a61c',
                p: '#934fbb',
                w: 'white',
              }[pixel]
              if (!pigment) return
              ctx.fillStyle = pigment
              ctx.fillRect(
                x + Math.floor((14 - line.length) / 2),
                y + Math.floor((10 - lines.length) / 2),
                1,
                1
              )
            })
          )
          const artist = button('', () => jump(agent))
          artist.title = name + ' by ' + agent.name
          artist.setAttribute('aria-label', artist.title)
          artist.append(picture, el('span', agent.name))
          wall.append(artist)
        }
      }
      if (wall.childElementCount) frag.append(gallery(canvas, wall))
    }
    frag.append(box)
  }
  for (const row of rows) {
    if (view === 'tree') treeRows.set(row.agent.uid, row)
    const { agent: a, depth, children, run } = row
    const phase = run?.phase || fleet.phase(a, Date.now())
    const choose = button('', () => select(row), 'choose')
    choose.append(portrait(a))
    if (field) {
      choose.className = fleet.busy(a) ? 'green' : ''
      choose.append(el('span', a.name), badge(phase))
      row.node = choose
    } else {
      const label = el('div', '', 'label')
      label.append(
        el('strong', a.name),
        el(
          'small',
          run ? stamp(run.started) : a.profiles?.join(' + ') || a.runtime || a.uid.slice(0, 8)
        )
      )
      choose.append(label, badge(phase))
      const line = (row.node = el('div', '', 'row'))
      if (depth) line.append(el('span', '  '.repeat(Math.min(depth - 1, 4)) + ' └', 'branch'))
      if (children && !query) {
        const toggle = button(folded.has(a.uid) ? '›' : '⌄', () => fold(a), 'fold')
        toggle.setAttribute('aria-label', 'Toggle ' + a.name)
        toggle.setAttribute('aria-expanded', !folded.has(a.uid))
        line.append(toggle)
      } else if (!history) line.append(el('span', '', 'fold'))
      line.append(choose)
    }
    row.node.classList.toggle('selected', row === selected)
    box.append(row.node)
  }
  if (!rows.length)
    box.append(
      el(
        'p',
        query
          ? 'No matches'
          : history
          ? 'No runs on this page'
          : cave
          ? 'No sleeping agents'
          : 'No visible agents',
        'empty'
      )
    )
  rowsBox.replaceChildren(frag)
  const wall = rowsBox.querySelector('.wall')
  if (wall) {
    if (wallOffset) wall.scrollLeft = wallOffset
    wallObserver.observe(wall)
  }
  $('aside').hidden = !selected
  if (selected) {
    uid = selected.agent.uid
    runId = selected.run?.uid
    details(selected)
  } else {
    uid = runId = undefined
    main.classList.remove('inspecting')
  }
  if (saved) {
    restoring = undefined
    const state = resume(saved, selected)
    rowsBox.scrollTop = listTop = saved.top
    wallLeft = wallOffset
    main.classList.toggle('inspecting', !!state.inspect && mobile.matches)
    detail.scrollTop = state.detailTop || 0
    if (state.mailbox) chat(selected.agent)
  }
  scheduleSave()
}
function details({ agent: a, run }) {
  const hero = el('div', '', 'hero'),
    canvas = el('canvas', '', 'scenery')
  landscape(canvas, cave && view === 'field')
  hero.append(canvas, portrait(a, true))
  const body = el('div', '', 'details'),
    title = el('div', '', 'line')
  const runs = fleet.owned(a.uid, 'run').sort((x, y) => y.started.localeCompare(x.started))
  title.append(el('h2', a.name), badge(run?.phase || fleet.phase(a, Date.now())))
  body.append(title, el('small', a.uid.slice(0, 8) + ' · ' + (a.runtime || 'On demand')))
  const actions = el('div', '', 'actions')
  actions.append(
    button('Chat', () => chat(a), 'primary', 'chat'),
    button('Create subagent', () => chat(a, true), '', 'wand')
  )
  if (!hidden(a)) body.append(actions)
  const dl = el('dl')
  function fact(k, v) {
    const dd = el('dd')
    dd.append(v || '—')
    dl.append(el('dt', k), dd)
  }
  const owner = fleet.agents.get(a.owner)
  if (run) {
    fact('Run', run.name)
    fact('Started', stamp(run.started))
    fact('Activity', run.activity)
    fact('Run UID', run.uid)
  }
  fact(
    'Owner',
    owner ? button(owner.name, () => jump(owner), 'link') : a.owner ? 'Unavailable' : 'Root agent'
  )
  fact('Profiles', a.profiles?.join(', '))
  fact('Last run', stamp(a.last_run))
  for (const s of fleet.owned(a.uid, 'schedule'))
    fact(s.paused ? 'Paused' : 'Schedule', s.cron + ' · ' + s.timezone)
  body.append(dl)
  if (!run) {
    body.append(el('hr'), el('h3', 'Live runs'))
    if (!runs.length) body.append(el('p', 'No active runs', 'muted compact'))
    for (const r of runs) {
      const line = el('div', '', 'line compact')
      line.append(el('span', r.activity || r.name), badge(r.phase))
      body.append(line)
    }
  }
  if (!['Retiring', 'Retired'].includes(a.state)) {
    const controls = el('div', '', 'line')
    controls.append(
      button('Resources', () => resources(a)),
      button(a.state === 'Suspended' ? 'Resume' : 'Suspend', () => manage(a)),
      button('Retire', () => manage(a, true), 'red')
    )
    body.append(el('hr'), controls)
  }
  detail.replaceChildren(hero, body)
}
function jump(a) {
  folded.clear()
  switchView('tree')
  const row = rows.find((r) => r.agent.uid === a.uid)
  if (row) select(row)
}
function prompt(title, text, accept, fn, typed) {
  const dialog = $('#prompt')
  const actions = el('div', '', 'actions')
  const input = el('input')
  input.placeholder = typed || ''
  const go = button(
    accept,
    async () => {
      dialog.close()
      try {
        await fn()
      } catch (e) {
        toast(e.message)
      }
    },
    typed ? 'red' : 'primary'
  )
  dialog.replaceChildren(el('h2', title), el('p', text))
  if (typed) {
    go.disabled = true
    input.oninput = () => (go.disabled = input.value !== typed)
    dialog.append(input)
  }
  if (accept !== 'Close') actions.append(button('Cancel', () => dialog.close()))
  actions.append(go)
  dialog.append(actions)
  dialog.showModal()
  if (typed) input.focus()
  dialog.onkeydown = (e) => {
    if (e.key === 'Enter' && e.target === input) {
      e.preventDefault()
      go.click()
    }
  }
}
async function resources(a) {
  if (!a || ['Deleting', 'Retiring', 'Retired'].includes(a.state)) return
  const target = { name: a.name, uid: a.uid }
  const dialog = $('#prompt')
  const viewId = sessionView
  let info
  try {
    info = await api('resources', target)
  } catch (e) {
    return toast(e.message)
  }
  if (viewId !== sessionView || document.querySelector('dialog[open]') || !fleet.agents.has(a.uid))
    return
  const form = el('form', '', 'sizing')
  const heading = el('h2', a.name + ' · Resources')
  const source = el('small')
  const note = el('p')
  note.setAttribute('role', 'status')
  const grid = el('div', '', 'sizes')
  grid.append(el('span', 'Sandbox'), el('span', 'CPU (m)'), el('span', 'RAM (MiB)'))
  for (const role of ['agent', 'tools']) {
    grid.append(el('strong', role === 'agent' ? 'Agent' : 'Each tool pod'))
    for (const key of ['cpuMillis', 'memoryMiB']) {
      const input = el('input')
      input.type = 'number'
      input.inputMode = 'numeric'
      input.min = 1
      input.max = info.maximum[key]
      input.required = true
      input.name = role + '-' + key
      input.setAttribute(
        'aria-label',
        role + (key === 'cpuMillis' ? ' CPU millicores' : ' memory MiB')
      )
      grid.append(input)
    }
  }
  const gpu = el('input')
  gpu.type = 'checkbox'
  const gpuLabel = el('label', '', 'gpu-option')
  gpuLabel.append(gpu, el('span', 'Agent GPU · 1 time slice'))
  const allowed = info.sharedGpu && !info.secure
  const hint = el(
    'small',
    allowed
      ? 'GPU memory is shared.'
      : info.secure
      ? 'GPU unavailable with secure isolation.'
      : 'GPU sharing disabled by deployment.'
  )
  const actions = el('div', '', 'actions')
  const save = el('button', 'Save', 'primary')
  save.type = 'submit'
  const cancel = button('Cancel', () => dialog.close())
  const reset = button('Defaults', () => load(info.defaults, true))
  cancel.type = reset.type = 'button'
  actions.append(reset, cancel, save)
  const input = (role, key) => form.elements.namedItem(role + '-' + key)
  let inherit,
    saving = false
  function mode(defaults) {
    inherit = defaults
    source.textContent =
      (info.secure ? 'Secure' : 'Standard') + ' · ' + (inherit ? 'Deployment defaults' : 'Custom')
    save.disabled = saving || (gpu.checked && !allowed)
  }
  function load(values, defaults) {
    for (const role of ['agent', 'tools'])
      for (const key of ['cpuMillis', 'memoryMiB']) input(role, key).value = values[role][key]
    gpu.checked = values.gpu
    gpu.disabled = !allowed && !gpu.checked
    mode(defaults)
  }
  form.oninput = () => mode(false)
  const size = (role) => ({
    cpuMillis: input(role, 'cpuMillis').valueAsNumber,
    memoryMiB: input(role, 'memoryMiB').valueAsNumber,
  })
  form.onsubmit = async (event) => {
    event.preventDefault()
    if (save.disabled || viewId !== sessionView) return
    saving = true
    save.disabled = true
    const values = inherit ? null : { agent: size('agent'), tools: size('tools'), gpu: gpu.checked }
    try {
      const result = await api('setResources', {
        ...target,
        previous: info.inherited ? null : info.resources,
        resources: values,
      })
      if (!result.saved) throw Error(result.problem || 'Unable to save resources.')
      if (dialog.contains(form)) dialog.close()
      toast('Resources saved for new runs')
    } catch (e) {
      note.textContent = e.message
      saving = false
      mode(inherit)
    }
  }
  note.textContent = 'Requests equal limits. Changes apply to new runs. 1000m = 1 CPU.'
  form.append(
    heading,
    source,
    grid,
    el(
      'small',
      'Per sandbox · max ' + info.maximum.cpuMillis + 'm / ' + info.maximum.memoryMiB + ' MiB'
    ),
    gpuLabel,
    hint,
    note,
    actions
  )
  load(info.resources, info.inherited)
  dialog.onkeydown = null
  dialog.replaceChildren(form)
  dialog.showModal()
}
function manage(a, retire = false) {
  if (!a || ['Retiring', 'Retired'].includes(a.state)) return
  const action = retire ? 'retire' : a.state === 'Suspended' ? 'resume' : 'suspend'
  const title = action[0].toUpperCase() + action.slice(1)
  prompt(
    title + ' ' + a.name + '?',
    retire
      ? 'Permanent. Children move to the next surviving parent. Type ' + a.name + ' to confirm.'
      : action === 'suspend'
      ? 'Block new runs and let active work finish. Use Show suspended to find this agent again.'
      : 'Allow new work for this agent.',
    title,
    async () => {
      if (fleet.agents.get(a.uid)?.state !== a.state)
        throw Error('Agent changed. Check its status.')
      await api(action, { uid: a.uid, name: a.name, confirm: retire ? a.name : undefined })
      toast('Request accepted')
    },
    retire ? a.name : null
  )
}
function chat(a, tower = false) {
  if (a && !hidden(a)) {
    openChat({ a, tower, fleet, api, prompt })
    scheduleSave()
  }
}
$('#profile').onclick = () => {
  prompt(
    'Sign out?',
    'Close this browser session and clear the current view.',
    'Sign out',
    async () => {
      await api('logout')
      signIn()
    }
  )
  if (passkeys) {
    const dialog = $('#prompt')
    dialog.querySelector('h2').textContent = $('#profile').textContent
    dialog.querySelector('p').textContent =
      'Register a passkey on this device for browser and CLI sign-in.'
    dialog.querySelector('p').after(
      button('Register passkey', async () => {
        dialog.close()
        try {
          await usePasskey(api, true)
          toast('Passkey registered')
        } catch (e) {
          toast(e.message)
        }
      })
    )
  }
}
$('#refresh').onclick = () => {
  if (!main.hidden) connect()
  else location.reload()
}
$('#filter').onclick = () => {
  show = !show
  render()
}
$('#cave').onclick = () => {
  cave = !cave
  render()
}
$('#prev').onclick = () => historyPage(page - 1)
$('#next').onclick = () => historyPage(page + 1)
$('#back').onclick = () => {
  main.classList.remove('inspecting')
  rowsBox.scrollTop = listTop
  const wall = rowsBox.querySelector('.wall')
  if (wall) wall.scrollLeft = wallLeft
  scheduleSave()
}
search.oninput = () => {
  restoring = undefined
  render()
}
document
  .querySelectorAll('[data-view]')
  .forEach((b) => (b.onclick = () => switchView(b.dataset.view)))
document.addEventListener('keydown', (e) => {
  if (!online || e.ctrlKey || e.altKey || e.metaKey || document.querySelector('dialog[open]'))
    return
  const k = e.key
  if (e.target === search) {
    if (k === 'Escape') {
      search.value = ''
      search.blur()
      render()
    }
    return
  }
  const n = rows.findIndex((r) => (view === 'runs' ? r.run.uid === runId : r.agent.uid === uid))
  const a = rows[n]?.agent
  if (['1', '2', '3'].includes(k)) switchView(views[Number(k) - 1])
  else if (k === 'c') switchView(views[(views.indexOf(view) + 1) % 3])
  else if (k === '/') search.focus()
  else if (k === 'r') connect()
  else if (k === 'z') {
    if (view !== 'field') switchView('field')
    $('#cave').click()
  } else if (k === 'S') $('#filter').click()
  else if (k === 'Escape') $('#back').click()
  else if (k === '?')
    prompt(
      'Keyboard shortcuts',
      '1 Tree   2 Runs   3 Field   c Cycle\n↑ ↓ Select   ← → Fold   g G First / last\n/ Search   z Cave   r Refresh\nm Chat   w Create subagent   u Resources\ns Suspend / resume   Shift+S Show hidden\nShift+R Retire   Esc Back',
      'Close',
      () => {}
    )
  else if (view === 'runs' && k === 'PageDown') $('#next').click()
  else if (view === 'runs' && k === 'PageUp') $('#prev').click()
  else if (!a) return
  else if (k === 'm' || k === 'w') chat(a, k === 'w')
  else if (k === 'u') resources(a)
  else if (k === 's' || k === 'R') manage(a, k === 'R')
  else if (['j', 'k', 'ArrowDown', 'ArrowUp', 'g', 'G'].includes(k)) {
    const i =
      k === 'g' ? 0 : k === 'G' ? rows.length - 1 : n + (['j', 'ArrowDown'].includes(k) ? 1 : -1)
    if (rows[i]) select(rows[i], false)
  } else if (['Enter', ' '].includes(k) && e.target.tagName !== 'BUTTON') {
    if (mobile.matches) select(rows[n])
    else if (view === 'tree') fold(a)
  } else if (view === 'tree' && ['h', 'l', 'ArrowRight', 'ArrowLeft'].includes(k)) {
    const left = ['h', 'ArrowLeft'].includes(k)
    const parent = rows.find((r) => r.agent.uid === a.owner)
    if (left && parent && (folded.has(uid) || !rows[n].children)) select(parent, false)
    else fold(a, left)
  } else return
  e.preventDefault()
})
window.addEventListener('hashchange', () => {
  if (location.hash.startsWith('#cli=')) location.reload()
})
try {
  const [info] = await Promise.all([
    fetch('/api/session').then((response) => response.json()),
    fetch('/navigation.wasm')
      .then((response) => response.arrayBuffer())
      .then(loadNavigation)
      .catch(() => console.warn('Grove navigation module unavailable. Using basic selection.')),
  ])
  if (info.demo) demo = await import('./demo.js')
  passkeys = !!info.passkeys && !!window.PublicKeyCredential
  const cli = cliRequest()
  const keyButton = $('#passkey')
  keyButton.hidden = !passkeys
  keyButton.onclick = async () => {
    keyButton.disabled = true
    $('#login output').textContent = ''
    try {
      const session = await usePasskey(api, false, cli)
      if (!cli) start(session)
    } catch (e) {
      $('output').textContent = e.message
    } finally {
      keyButton.disabled = false
    }
  }
  if (cli) {
    signIn()
    $('#login h2').textContent = 'Sign in to Grove CLI'
    $('#cli-note').hidden = false
    $('#login label').hidden = $('#login button[type=submit]').hidden = true
    if (!passkeys)
      $('output').textContent = 'Passkeys unavailable. Check your browser and deployment.'
  } else if (demo || info.user) start(info)
  else signIn()
} catch {
  status('Offline')
  toast('Cannot load Grove. Refresh to retry.')
}
