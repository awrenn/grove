// Palette, FNV defaults and portrait geometry follow agent-operator/src/{looks,appearance}.rs.
const colors = {
  sky: '#79c5ff',
  mint: '#64e7ba',
  gold: '#ffca73',
  rose: '#ff8a97',
  violet: '#c7a4ff',
  pink: '#f69cdc',
  ember: '#ff7c4c',
  peach: '#ffbb9a',
  lime: '#bcea62',
  jade: '#30c994',
  ice: '#98f2ff',
  indigo: '#8897ff',
  pearl: '#faf3db',
  silver: '#b3c6d5',
}
const hats = {
  crest: '  ▄█▄  ',
  ears: '▄     ▄',
  horns: ' ▄   ▄ ',
  antennae: ' ▀▄ ▄▀ ',
  halo: ' ▄▀▀▀▄ ',
  tufts: ' ▄█ █▄ ',
  crown: ' █▄█▄█ ',
  sprout: '  ▀▄▀  ',
  wings: '▀▄   ▄▀',
  bow: ' ▄▀▄▀▄ ',
  brim: '▄▄███▄▄',
  mushroom: '▄▀▀█▀▀▄',
  wave: '▄▀▄ ▄▀▄',
  spikes: '█▄█▄█▄█',
  comb: '  ███▄ ',
  none: '       ',
}
const faces = {
  smile: '•ᴗ•',
  happy: '^‿^',
  serious: '•_•',
  curious: 'o.o',
  bright: '◕‿◕',
  skeptical: '¬.¬',
  dizzy: '×_×',
  content: '=ᴗ=',
  surprised: '°ᴗ°',
  cat: '•ω•',
  wink: '-ᴗ•',
  laugh: '>o<',
  dreamy: '*ᴗ*',
  sleepy: '-.-',
  worried: 'o~o',
  tearful: 'T_T',
  mischief: '^ω-',
  focused: '>_<',
  whistle: '•3•',
  delighted: '^o^',
}
const eyes = {
  '-': [0, 7, 0],
  T: [7, 2, 2],
  '*': [5, 7, 5],
  '>': [4, 2, 4],
  '<': [1, 2, 4],
  '^': [2, 5, 0],
  '×': [5, 2, 5],
  '¬': [7, 0, 1],
  '=': [7, 0, 7],
  o: [2, 5, 2],
  '°': [2, 5, 2],
  '◕': [6, 7, 7],
}
const mouths = {
  3: [6, 2, 6],
  o: [14, 17, 14],
  '~': [0, 9, 22],
  _: [0, 0, 14],
  '.': [0, 0, 4],
  ω: [0, 21, 10],
}
const bg = '#0f1420',
  gold = colors.gold,
  ivory = '#fff6d0'
function mix(a, b, p) {
  return (
    '#' +
    [1, 3, 5]
      .map((i) =>
        Math.floor(parseInt(a.slice(i, i + 2), 16) * (1 - p) + parseInt(b.slice(i, i + 2), 16) * p)
          .toString(16)
          .padStart(2, '0')
      )
      .join('')
  )
}
export function avatar(canvas, a, large = false) {
  const ctx = canvas.getContext('2d')
  canvas.width = 21
  canvas.height = 21
  let h = 2166136261
  for (const b of new TextEncoder().encode(a.uid)) h = Math.imul(h ^ b, 16777619) >>> 0
  let style = {}
  try {
    style = JSON.parse(a.appearance || '{}') || {}
  } catch {}
  const s = { ...style.avatar, ...(large ? style.portrait : {}) }
  const palette = (key) => (Object.hasOwn(colors, key) ? colors[key] : null)
  const tint = palette(s.color) || Object.values(colors)[(h >>> 8) % 6]
  const accent = palette(s.accent)
  const face = Object.hasOwn(faces, s.expression)
    ? faces[s.expression]
    : typeof s.expression === 'string' && s.expression.length === 3
    ? s.expression
    : Object.values(faces)[h % 10]
  let hat = Object.hasOwn(hats, s.headpiece)
    ? hats[s.headpiece]
    : Object.values(hats)[(h >>> 16) % 6]
  if (/^[.#]{7}\/[.#]{7}$/.test(s.headpiece))
    hat = [...s.headpiece.slice(0, 7)]
      .map((x, i) => ' ▄▀█'[(x === '#' ? 2 : 0) + (s.headpiece[i + 8] === '#' ? 1 : 0)])
      .join('')
  const dark = mix(tint, bg, 0.65),
    shade = mix(tint, bg, 0.3),
    light = mix(tint, ivory, 0.4)
  const brim = accent || tint
  for (let y = 0; y < 21; y++)
    for (let x = 0; x < 21; x++) {
      const d = Math.abs(x - 10),
        mark = hat[Math.floor(x / 3)]
      const radius = [5, 7, 8, 9, 9, 9, 9, 9, 9, 8, 6][y - 4] ?? -1
      let paint
      if (y < 4 && (mark === '█' || mark === (y < 2 ? '▀' : '▄')))
        paint = [mix(brim, ivory, 0.4), brim, mix(brim, bg, 0.55)][x % 3]
      if (d <= radius) {
        const eye = eyes[face[x < 10 ? 0 : 2]] || [2, 7, 2]
        const mouth = mouths[face[1]] || [0, 17, 14]
        paint =
          d === radius || y === 14
            ? dark
            : y === 5 || (x < 5 && y <= 8)
            ? light
            : x >= 17 || y >= 13
            ? shade
            : tint
        if (
          (d >= 3 && d <= 5 && eye[y - 8] & (4 >> (x - 5) % 8)) ||
          (d <= 2 && mouth[y - 10] & (16 >> (x - 8)))
        )
          paint = bg
        if (y === 11 && d >= 5 && d <= 6) paint = mix(tint, '#f26477', 0.5)
      }
      if (y >= 15 && d <= y - 10)
        paint =
          d === 0 && y === 16
            ? ivory
            : d === 0 || (d === 1 && y === 16) || d === y - 14
            ? accent || gold
            : dark
      if (paint) {
        ctx.fillStyle = paint
        ctx.fillRect(x, y, 1, 1)
      }
    }
}

// Low resolution, deterministic layers keep the landscape crisp at any zoom.
export function landscape(c, cave = false) {
  const g = c.getContext('2d'),
    w = (c.width = 300),
    h = (c.height = 100)
  let seed = 40
  const rand = () => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) / 4294967296
  function rect(x, y, b, t, color) {
    g.fillStyle = color
    g.fillRect(Math.floor(x), Math.floor(y), Math.ceil(b), Math.ceil(t))
  }
  if (cave) {
    // Strata and amethyst clusters around the edges leave the wall clear for the art.
    for (let y = 0; y < h; y++) rect(0, y, w, 1, mix('#53406e', '#1c192f', Math.min(1, y / 90)))
    for (let x = 0; x < w; x++) {
      const ridge = 7 + Math.sin(x / 18) * 4 + Math.cos(x / 7) * 3
      const tip = ridge + 6 + Math.abs((x % 19) - 10) + rand() * 2
      rect(x, 0, 1, tip, '#433361')
      rect(x, 0, 1, ridge + 6 + rand() * 3, '#31274c')
      rect(x, 0, 1, ridge + rand() * 2, '#211c38')
      const floor = 92 + Math.sin(x / 9) * 2 + rand() * 2
      rect(x, floor, 1, 10, '#352952')
      rect(x, floor + 1, 1, 10, '#1c192f')
    }
    for (let i = 0; i < 150; i++) {
      const x = rand() * w,
        y = 12 + rand() * 80
      rect(x, y, 1, 1, i % 5 ? '#79669d' : '#ffc38a')
      if (i % 17 === 0) {
        rect(x - 1, y, 3, 1, '#e1afea')
        rect(x, y - 1, 1, 3, '#e1afea')
      }
    }
    for (const side of [1, -1]) {
      for (const [x, size, lean] of [
        [9, 22, -0.2],
        [16, 16, 0.35],
        [27, 9, -0.1],
        [6, 11, 0.35],
        [40, 6, 0.4],
      ]) {
        for (let i = 0; i < size; i++) {
          const center = Math.floor((side === 1 ? 0 : w) + side * (x + i * lean))
          const radius = Math.min(Math.ceil(size / 6), size - i)
          rect(center - radius, 94 - i, radius, 1, '#9275ed')
          rect(center, 94 - i, radius, 1, '#54409e')
          rect(center - radius, 94 - i, 1, 1, '#d3b2ff')
        }
      }
    }
    return
  }
  for (let y = 0; y < h; y++) rect(0, y, w, 1, mix('#10182e', '#437490', y / h))
  for (let i = 0; i < 115; i++) {
    const x = rand() * w,
      y = rand() * 55
    rect(x, y, 1, 1, '#99c7dd')
    if (i % 13 === 0) {
      rect(x - 1, y, 3, 1, ivory)
      rect(x, y - 1, 1, 3, ivory)
    }
  }
  for (let y = -8; y <= 8; y++)
    for (let x = -8; x <= 8; x++) {
      if (x * x + y * y < 70 && (x - 4) ** 2 + (y + 3) ** 2 >= 56)
        rect(228 + x, 20 + y, 1, 1, ivory)
    }
  function pine(x, y, r, col, lit) {
    rect(x - 1, y - r, 2, r, col)
    for (let i = 0; i < r; i++) {
      const b = Math.floor(((i % Math.ceil(r / 4)) + i * 0.34) * 0.51)
      rect(x - b, y - r + i, b * 2 + 1, 1, col)
      if (rand() < 0.6) rect(x - b, y - r + i, Math.max(1, b * 0.45), 1, lit)
    }
  }
  for (let layer = 0; layer < 3; layer++) {
    const color = ['#283e5d', '#1b354b', '#102938'][layer]
    for (let x = 0; x < w; x++) {
      const y = 49 + layer * 10 + Math.sin(x / 19 + layer) * 5 + Math.cos(x / 9) * 2 + rand() * 3
      rect(x, y, 1, h, color)
      if (x % 5 === 0) pine(x, y + 4, 7 + rand() * 14, color, color)
    }
  }
  for (let i = 0; i < 30; i++) {
    const x = rand() * 110
    pine(i % 2 ? x : w - x, 86, 13 + rand() * 35 + (110 - x) * 0.18, '#0b2231', '#174153')
  }
  for (let x = 0; x < w; x++) {
    const y = 76 + Math.sin(x / 27) * 3 + rand() * 2
    rect(x, y, 1, h, '#1b4d4c')
    rect(x, y, 1, 2, '#388275')
    rect(x, y + 6 + rand() * 3, 1, h, '#14323c')
  }
  for (let i = 0; i < 180; i++)
    rect(rand() * w, 73 + rand() * 27, rand() * 3, 1, i % 12 ? '#377675' : gold)
  for (const x of [8, 32, 52, 249, 271, 293]) pine(x, 96, 55 + rand() * 33, '#0a1926', '#133c42')
}
