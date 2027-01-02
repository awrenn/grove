// Browser-only fixtures. Loaded exclusively with --demo.
const agents = new Map(),
  mail = new Map(),
  runs = []
let publish,
  seq = 0
const now = Math.floor(Date.now() / 1000)
function add(
  name,
  owner,
  profile,
  color,
  headpiece,
  expression = 'smile',
  state = 'Enabled',
  idle = false
) {
  const uid = crypto.randomUUID()
  const a = {
    name,
    uid,
    owner,
    profiles: [profile],
    state,
    runtime: owner ? 'On demand' : 'Persistent',
    kind: 'agent',
    created: now - 87000,
    last_run: now - (idle ? 7200 : 300),
    appearance: JSON.stringify({
      avatar: { color, headpiece, expression, accent: owner ? 'match' : 'gold' },
    }),
  }
  agents.set(uid, a)
  return uid
}
const root = add('shepherd', null, 'Coordinator', 'mint', 'crown', 'happy')
const ash = add('ash', root, 'Engineering', 'sky', 'ears', 'cat')
const clover = add('clover', ash, 'Testing', 'lime', 'sprout', 'bright')
const finch = add('finch', ash, 'Code review', 'peach', 'antennae', 'focused')
const atlas = add('atlas', root, 'Research', 'violet', 'brim', 'curious')
const lumen = add('lumen', atlas, 'Archives', 'gold', 'halo', 'sleepy', 'Enabled', true)
const fern = add('fern', root, 'Garden notes', 'jade', 'mushroom', 'happy')
const miso = add('miso', root, 'Inbox', 'pink', 'ears', 'cat')
add('orbit', root, 'Monitoring', 'indigo', 'crest', 'serious', 'Suspended')
function run(agent, name, phase = 'Running', ago = 60) {
  return {
    kind: 'run',
    uid: crypto.randomUUID(),
    agent,
    name,
    phase,
    started: new Date((now - ago) * 1000).toISOString(),
  }
}
runs.push(
  run(root, 'Coordinate daily tasks'),
  run(ash, 'Check the build'),
  run(atlas, 'Read field notes')
)
agents.get(ash).doodles = { sun: '..y../.yyy./yyyyy/.yyy./..y..' }
agents.get(root).doodles = { grove: '...g.../..ggg../.ggggg./..ggg../ggggggg/...#...' }
agents.get(clover).doodles = {
  bloom: '...rr.../..rrrr../.rryyrr./..rrrr../...rr.../.g.g..g./..gggg../...g....',
}
agents.get(finch).doodles = {
  heart: '.rr..rr./rrrrrrrr/rwrrrrrr/rrrrrrrr/.rrrrrr./..rrrr../...rr...',
}
agents.get(atlas).doodles = { peak: '....w..../...www.../..bwwpb../.bbbbppp./bbbbbbppp' }
agents.get(lumen).doodles = {
  moon: '..yyy.../.yy...../yy....y./yy...yyy/yy....y./.yy..y../..yyy...',
}
agents.get(fern).doodles = { sprout: '.....gg./.gg.ggg./.gggg.../...g..../...g..../..###...' }
agents.get(miso).doodles = { cat: '#.....#./##...##./#######./#w###w#./###r###./.#####..' }
const archive = [
  run(ash, 'Test gateway', 'Succeeded', 680),
  run(root, 'Collect updates', 'Succeeded', 1200),
  run(atlas, 'Check sources', 'Failed', 2400),
]
export function subscribe(callback) {
  publish = callback
  publish(
    {
      updated: [
        ...agents.values(),
        ...runs,
        { uid: 'schedule', kind: 'schedule', agent: root, cron: '0 8 * * *', timezone: 'UTC' },
      ],
    },
    true
  )
}
const allocations = new Map()
export async function request(action, input) {
  if (action === 'history') return { runs: archive }
  const a = agents.get(input.uid)
  if (!a) throw Error('Unknown demo agent')
  if (action === 'resources') {
    const defaults = {
      agent: { cpuMillis: 2000, memoryMiB: 4096 },
      tools: { cpuMillis: 1000, memoryMiB: 1024 },
      gpu: false,
    }
    return {
      uid: a.uid,
      inherited: !allocations.get(a.uid),
      resources: allocations.get(a.uid) || defaults,
      defaults,
      secure: false,
      sharedGpu: true,
      maximum: { cpuMillis: 8000, memoryMiB: 32768 },
    }
  }
  if (action === 'setResources') {
    allocations.set(a.uid, input.resources)
    return { uid: a.uid, saved: true }
  }
  if (action !== 'mail') {
    const state = { suspend: 'Suspended', resume: 'Enabled', retire: 'Retired' }[action]
    agents.set(a.uid, { ...a, state })
    publish({ updated: [agents.get(a.uid)] })
    return { uid: a.uid }
  }
  const key = input.conversation || a.uid
  if (!mail.has(key)) mail.set(key, [])
  const rows = mail.get(key)
  if (!input.body)
    return {
      enabled: a.state === 'Enabled',
      messages: rows.filter(([h]) => h.id > input.after).slice(0, 50),
      human: 'you',
      temporaryChildren: rows.length % 2,
    }
  const sent = ++seq
  rows.push([{ source: 'you', id: sent }, input.body])
  let text =
    'Demo reply from ' + a.name + ' · I received your message. This conversation stays in this tab.'
  if (input.conversation && input.body.startsWith('Wizard Tower')) {
    const tag = input.body.match(/GROVE-PAPER-\w+/)[0]
    text =
      'I drafted a small helper. Edit the fields before filing.\n' +
      tag +
      '\n' +
      JSON.stringify({
        name: 'scout',
        instructions: input.body.split('User request:\n').at(-1),
        capabilities: [],
        access: 'operator',
      })
  } else if (input.conversation) {
    const form = JSON.parse(input.body.split('Reviewed form:\n').at(-1))
    if ([...agents.values()].some((b) => b.name === form.name))
      text = 'Revise ' + form.name + ' · That name is taken.'
    else {
      const id = add(form.name, a.uid, 'New subagent', 'sky', 'sprout')
      publish({ updated: [agents.get(id)] })
      text = 'Created ' + form.name + ' · ' + id + ' · ' + a.uid
    }
  }
  rows.push([{ source: a.uid, id: ++seq, in_reply_to: sent }, text])
  return { sent }
}
