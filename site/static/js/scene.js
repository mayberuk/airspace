/* Clouds are built from the same rounded bars as the test blocks. */
const SHAPES = [
  [[60, 0, 90], [24, 16, 176], [0, 32, 130], [96, 32, 170], [48, 48, 150]],
  [[80, 0, 120], [0, 16, 150], [120, 16, 130], [36, 32, 210]],
  [[50, 0, 70], [10, 16, 160], [40, 32, 200], [0, 48, 120]],
];
const CLOUDS = [
  { shape: 0, size: 270, x: .1, y: .2, pace: .22, wind: 5 }, { shape: 1, size: 190, x: .74, y: .11, pace: .15, wind: 3 },
  { shape: 2, size: 330, x: .66, y: .43, pace: .4, wind: 8, near: 1 }, { shape: 0, size: 170, x: .03, y: .56, pace: .13, wind: 3 },
  { shape: 1, size: 350, x: .93, y: .66, pace: .46, wind: 9, near: 1 }, { shape: 2, size: 220, x: .36, y: .82, pace: .27, wind: 5 },
  { shape: 0, size: 300, x: .16, y: .98, pace: .36, wind: 7, near: 1 },
];
const over = (v, n) => ((v % n) + n) % n;
$('#clouds').innerHTML = CLOUDS.map(c => `<svg class="cloud${c.near ? ' near' : ''}" viewBox="0 0 270 66">${SHAPES[c.shape].map(([x, y, w]) => `<rect x="${x}" y="${y}" width="${w}" height="17" rx="8.5"/>`).join('')}</svg>`).join('');
const puffy = $$('.cloud', $('#clouds')); let breeze = 0;
/* Each cloud climbs at its own pace as the page scrolls. Past the top it returns from below, somewhere else across. */
function sky(dt) {
  breeze += dt; const w = innerWidth, h = innerHeight + 220, k = w < 720 ? .55 : 1;
  CLOUDS.forEach((c, i) => {
    const size = c.size * k, climb = c.y * h - scrollY * (still ? 1 : c.pace), lap = Math.floor(climb / h), span = w + size;
    puffy[i].style.width = size + 'px';
    puffy[i].style.transform = `translate3d(${over((c.x - lap * .382) * span + breeze * c.wind, span) - size}px, ${over(climb, h) - 110}px, 0)`;
  });
}

/* The flight takes off at the departures board, crosses in the gaps and lands with the last section. */
const NS = 'http://www.w3.org/2000/svg', main = $('#top'), JET = 'M23 0C21-2.5 17-3.2 13-3.2H7L-6-21H-11L-4.500-3.100-15-2.600-20-8.500H-23.500L-20.500 0-23.500 8.500H-20L-15 2.600-4.500 3.100-11 21H-6L7 3.200H13C17 3.200 21 2.500 23 0Z';
const route = document.createElementNS(NS, 'svg'); route.setAttribute('class', 'route'); route.setAttribute('aria-hidden', 'true'); main.prepend(route);
const trip = { on: false, len: 0, at: 0, aim: 0, turn: 0, back: false, map: [], done: 0 };
function plot() {
  const W = main.clientWidth, margin = (W - $('#departures').clientWidth) / 2 + parseFloat(getComputedStyle($('#departures')).paddingLeft);
  trip.on = margin > 118; route.style.display = trip.on ? '' : 'none'; if (!trip.on) return;
  const top = main.getBoundingClientRect().top, at = (el, end) => el.getBoundingClientRect()[end ? 'bottom' : 'top'] - top;
  const stops = ['#departures', '#presets', '#measured', '#bare', '#close'].map(q => $(q)), lx = margin * .46, rx = W - margin * .46;
  let x = rx, d = `M${rx} ${at($('#board')) + 40}`; const fixes = [];
  stops.slice(1).forEach((el, i) => {
    const prev = at(stops[i], true), next = at(el) + (el.id === 'close' ? 0 : parseFloat(getComputedStyle(el).paddingTop));
    if (el.id === 'close') { d += `V${at(el, true) - 300}`; return; }
    const y1 = prev + 30, y2 = next - 12, to = x === rx ? lx : rx, mid = (y1 + y2) / 2;
    d += `V${y1}C${x} ${mid + 26} ${to} ${mid - 26} ${to} ${y2}`; x = to;
    fixes.push([x, (y2 + at(el, true)) / 2, ['PYTST', 'GOTST', 'CARGO'][i]]);
  });
  route.setAttribute('width', W); route.setAttribute('height', main.scrollHeight);
  route.innerHTML = `<path class="plan" d="${d}"/>${[260, 130, 50].map(() => `<path class="wake" d="${d}"/>`).join('')}`
    + fixes.map(([fx, fy, name]) => `<g class="fix" data-y="${fy}"><path d="M${fx} ${fy - 8}l7.500 13h-15z"/><text x="${fx + (fx < W / 2 ? -14 : 14)}" y="${fy + 3}" text-anchor="${fx < W / 2 ? 'end' : 'start'}">${name}</text></g>`).join('')
    + `<g class="jet"><path d="${JET}"/></g>`;
  trip.path = $('.plan', route); trip.len = trip.path.getTotalLength(); trip.jet = $('.jet', route); trip.wakes = $$('.wake', route); trip.fixes = $$('.fix', route);
  trip.map = Array.from({ length: 601 }, (_, i) => trip.path.getPointAtLength(trip.len * i / 600).y);
  aim(); trip.at = trip.aim; place(0);
}
const aim = () => {
  const y = innerHeight * .52 - main.getBoundingClientRect().top; let i = trip.map.findIndex(v => v >= y);
  if (i < 0) i = 600; const a = trip.map[i - 1] ?? trip.map[0], b = trip.map[i];
  trip.aim = trip.len * (i ? i - 1 + (b > a ? (y - a) / (b - a) : 1) : 0) / 600;
};
function place(dt) {
  const gap = trip.aim - trip.at, was = trip.at; trip.at += dt ? gap * (1 - Math.exp(-dt * 5.5)) : 0;
  const speed = dt ? (trip.at - was) / dt : 0; if (Math.abs(speed) > 60) trip.back = speed < 0;
  const p = trip.path.getPointAtLength(trip.at), q = trip.path.getPointAtLength(Math.min(trip.len, trip.at + 2)), o = trip.path.getPointAtLength(Math.max(0, trip.at - 2));
  let face = Math.atan2(q.y - o.y, q.x - o.x) * 180 / Math.PI + (trip.back ? 180 : 0), diff = ((face - trip.turn + 540) % 360) - 180;
  trip.turn += dt ? diff * (1 - Math.exp(-dt * 9)) : diff;
  const bank = 1 - Math.min(Math.abs(diff) / 90, .35), left = trip.len - trip.at, fade = Math.min(1, Math.max(0, (left - 20) / 90));
  trip.jet.setAttribute('transform', `translate(${p.x} ${p.y}) rotate(${trip.turn}) scale(${1.05} ${1.05 * bank})`); trip.jet.style.opacity = fade;
  const stretch = Math.min(1, Math.abs(speed) / 700 + .25);
  trip.wakes.forEach((w, i) => {
    const l = [260, 130, 50][i] * stretch, from = trip.back ? trip.at + 26 : Math.max(0, trip.at - l - 26);
    w.style.strokeDasharray = `0 ${from} ${trip.back ? l : Math.max(0, Math.min(l, trip.at - 26))} ${trip.len * 2}`; w.style.opacity = .3 * fade;
  });
  trip.fixes.forEach(f => f.classList.toggle('past', p.y > +f.dataset.y)); trip.done = trip.at / trip.len;
}

/* the airfield */
const land = $('#field'), r = land.getContext('2d'), P = {};
const paint = () => { for (const k of ['ground', 'cloud', 'cloud-2', 'dusk', 'hill', 'hill-2', 'land', 'tarmac', 'paint', 'jet', 'jet-2', 'ink', 'ink-2', 'ink-3', 'sage', 'glass', 'fail', 'line-2', 'tower-a', 'a0', 'a1', 'a2', 'a3', 'a4', 'run', 'wait', 'pass']) P[k] = tone(k); P.night = night(); };
let fw = 0, fh = 0, K = 1, U = 0, GY = 0, clock = 0, planes = [], puffs = [], strips = [], serial = 0;
/* The runway is seen from 14 degrees up, so depth shows as height on the page. */
const RISE = .24, FLAT = .971, LANE = 54, FULL = LEG - SAG, ground = z => GY + (3.75 - z * RISE) * K, deepen = z => 1 - .2 * z / FAR;
function strip(w, from, to) {
  const left = [], right = [], middle = [];
  for (let s = from; s <= to; s += 6) { const [x, z] = w.at(s), [x2, z2] = w.at(s + 1), l = Math.hypot(x2 - x, z2 - z), nx = -(z2 - z) / l * LANE / 2, nz = (x2 - x) / l * LANE / 2; left.push([x + nx, z + nz]); right.push([x - nx, z - nz]); middle.push([x, z]); }
  return { edge: [...left, ...right.reverse()], middle, open: x => middle.some(([mx, mz]) => Math.hypot(mx - x, mz - 55) < LANE * .56) };
}
function fit() {
  fw = land.clientWidth; fh = land.clientHeight; const d = Math.min(devicePixelRatio || 1, 2);
  land.width = fw * d; land.height = fh * d; r.setTransform(d, 0, 0, d, 0, 0);
  K = Math.min(1.2, Math.max(.58, fw / 1430)); GY = fh - $('footer').offsetHeight - 40 * K - 24; $('#close').style.setProperty('--field', fh - GY + 58 * K + 'px'); if (U === fw / K) return;
  U = fw / K; survey(U); strips = [strip(spot.out, spot.out.start, spot.out.end), strip(spot.off, spot.off.start, spot.off.end)]; if (planes.length) { planes = []; opened = false; watched = 0; }
}
const LIVERY = ['go', 'ts', 'py', 'kt', 'rs'];
function book(kind, at) {
  const n = [0, 2, 1, 4, 3][serial++ % 5], lang = LIVERY[n];
  const p = Object.assign(plane(kind, at), { n, lang, file: LANG[lang].file(['refunds', 'invoices', 'empty_cart', 'the_weird_one', 'uploads', 'leap_years', 'webhooks', 'search', 'time_zones'][serial % 9]), up: kind === 'in' ? 1 : 0, tag: 0, wake: [], took: (1.4 + (serial * 37 % 50) / 10).toFixed(1) });
  if (kind === 'out') p.stop = spot.hold; planes.push(p); return p;
}
const enter = (p, phase) => { p.phase = phase; p.age = 0; };
const holder = me => planes.find(p => p !== me && (p.phase === 'final' || p.phase === 'rollout' || p.phase === 'roll' || (p.phase === 'off' && p.z < 40)));
function tower(p) {
  if (p.phase === 'final') {
    if (p.touch) { enter(p, 'rollout'); for (let i = 0; i < 11; i++) puffs.push({ x: p.x + MAIN - 6 + i * 2.4, y: 2 + i % 2 * 3.6, w: 9 + i * 5 % 4 * 5, h: 5 + i % 3 * 1.4, up: 5 + i * 7 % 5 * 4.6, at: clock + i * .028, go: p.v * (.08 + i * 3 % 7 * .045) }); }
  } else if (p.phase === 'rollout') { if (p.s >= p.way.start) enter(p, 'off'); }
  else if (p.phase === 'taxi') { if (p.still) enter(p, 'hold'); }
  else if (p.phase === 'hold') {
    const h = holder(p); if (h) p.after = h.file;
    if (p.age > .9 && (!h || (h.phase === 'rollout' && h.x > spot.ready + 150) || h.phase === 'off')) { enter(p, 'lineup'); p.stop = spot.out.end + 62; book('out', -170); }
  } else if (p.phase === 'lineup') { const h = holder(p); p.after = h?.file; if (!h) { p.stop = undefined; if (p.s > spot.ready) enter(p, 'roll'); } }
  else if (p.phase === 'roll') { if (p.v > 118 && !p.called) { p.called = true; if (!planes.some(q => q.phase === 'final')) book('in', -190); } if (!p.touch && p.alt > SAG + .6) enter(p, 'climb'); }
}
function fly(dt) {
  clock += dt; const n = Math.max(1, Math.ceil(dt * 240));
  for (const p of [...planes]) {
    for (let i = 0; i < n; i++) push(p, dt / n); tower(p);
    const air = p.alt > 24 ? 1 : 0, wait = p.phase === 'taxi' || p.phase === 'hold' || p.phase === 'lineup', hidden = wait && planes.some(q => { const ahead = (q.x - p.x) * K; return q !== p && q.phase !== 'off' && q.phase !== 'climb' && (q.phase === 'final' ? q.alt < 34 : q.x > p.x) && ahead > -150 && ahead < 200; });
    p.tag = clamp(p.tag + (p.up === air && p.phase !== 'off' && !hidden ? dt * 3 : -dt * 4), 0, 1); if (p.tag === 0) p.up = air;
    if (p.phase === 'climb' && p.alt > 8) { p.wake.push([p.x - 20, p.alt + 2]); if (p.wake.length > 90) p.wake.shift(); }
  }
  planes = planes.filter(p => p.x < U + 260); puffs = puffs.filter(q => clock - q.at < 1.9);
}
const poly = (pts, fill) => { r.beginPath(); pts.forEach(([x, y], i) => r[i ? 'lineTo' : 'moveTo'](x, y)); r.closePath(); r.fillStyle = fill; r.fill(); };
const bar = (x, y, w, h, fill, rad = h / 2) => { r.fillStyle = fill; r.beginPath(); r.roundRect(x, y, Math.max(w, .1), h, Math.min(rad, h / 2, w / 2)); r.fill(); };
function mist(x, y, k, shape, fill, alpha) { r.globalAlpha = alpha; r.fillStyle = fill; r.beginPath(); for (const [bx, by, bw] of SHAPES[shape]) r.roundRect(x + bx * k, y + by * k, bw * k, 17 * k, 8.500 * k); r.fill(); r.globalAlpha = 1; }
/* A solid plane in its own axes: x to the nose, y up, z to one side. HULL is [x, height of the middle, radius], tail to nose. */
const HULL = [[-63, 4, 1.4], [-59, 3.4, 2.4], [-54, 2.7, 3.5], [-48, 1.85, 4.6], [-42, 1.1, 5.55], [-36, .45, 6.35], [-30, 0, 6.9], [-12, 0, 6.9], [6, 0, 6.9], [26, 0, 6.9], [45, 0, 6.9], [50, -.15, 6.4], [54, -.45, 5.4], [57, -.8, 4.2], [59.5, -1.1, 2.6]];
const at = x => { const i = Math.max(1, HULL.findIndex(h => h[0] >= x)), a = HULL[i - 1], b = HULL[i], t = (x - a[0]) / (b[0] - a[0]); return [a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]; };
const skin = (x, y, side) => { const [mid, rad] = at(x); return [x, y, side * Math.sqrt(Math.max(0, rad * rad - (y - mid) ** 2))]; };
const PANES = [];
for (const side of [-1, 1]) {
  for (let i = 0; i < 17; i++) if (i !== 8) { const x = -33 + i * 4.5; PANES.push([side, skin(x, .9, side), skin(x + 2.1, .9, side), skin(x + 2.1, 3.7, side), skin(x, 3.7, side)]); }
  PANES.push([side, skin(47.5, 2.3, side), skin(52, 2.1, side), skin(51.2, 4.5, side), skin(47.5, 5.1, side)], [side, skin(52.6, 2.1, side), [57.4, 2, side * 1], [54, 4.4, side * .8], skin(51.8, 4.5, side)]);
}
const HALF = [[60, 3], [50, 6.4], [15, 6.6], [-17, 58], [-26, 58], [-9, 6.6], [-45, 5], [-62, 22], [-68, 22], [-60, 2]], SHADE = [...HALF, ...HALF.map(([x, z]) => [x, -z]).reverse()];
function jet(p) {
  const k = deepen(p.z) * K, ox = p.x * K, base = ground(p.z), oy = base - p.y * FLAT * k, tone = !P.night && p.n === 4 ? P['ink-2'] : P['a' + p.n];
  const cy = Math.cos(p.head), sy = Math.sin(p.head), cp = Math.cos(p.th), sp = Math.sin(p.th), cr = Math.cos(p.lean), sr = Math.sin(p.lean);
  const world = ([x, y, z]) => { const y1 = y * cr + z * sr, z1 = z * cr - y * sr, x1 = x * cp - y1 * sp; return [x1 * cy - z1 * sy, x * sp + y1 * cp, x1 * sy + z1 * cy]; };
  const flat = ([x, y, z]) => [ox + x * k, oy - (y * FLAT + z * RISE) * k], see = q => flat(world(q)), depth = q => { const [, y, z] = world(q); return z * FLAT - y * RISE; };
  const facing = pts => pts.reduce((sum, [x, y], i) => { const [x2, y2] = pts[(i + 1) % pts.length]; return sum + x * y2 - x2 * y; }, 0);
  const trace = pts => { r.beginPath(); pts.forEach(([x, y], i) => r[i ? 'lineTo' : 'moveTo'](x, y)); r.closePath(); };
  if (p.alt < 170) { const fade = 1 - p.alt / 170, wide = 1 + p.alt * .0012; r.globalAlpha = (P.night ? .5 : .2) * fade; poly(SHADE.map(([x, z]) => [ox + (x * cy - z * sy) * wide * k, base - (x * sy + z * cy) * wide * RISE * k]), '#000'); r.globalAlpha = 1; }
  if (P.night && p.phase !== 'climb' && p.phase !== 'off' && cy > .2) {
    const a = see([50, -2, 0]), b = see([330, 12, 0]), c = see([330, -58, 0]), glow = r.createLinearGradient(a[0], a[1], (b[0] + c[0]) / 2, (b[1] + c[1]) / 2), full = p.phase === 'taxi' || p.phase === 'hold' ? .1 : .22 * cy;
    glow.addColorStop(0, `rgba(233,232,190,${full})`); glow.addColorStop(.35, `rgba(233,232,190,${full * .36})`); glow.addColorStop(.92, 'rgba(233,232,190,0)'); trace([a, b, c]); r.fillStyle = glow; r.fill();
  }
  const parts = [], plate = (pts, fill, edge, hem = 1.3) => parts.push([depth(pts.reduce((m, q) => m.map((v, i) => v + q[i] / pts.length), [0, 0, 0])), () => { trace(pts.map(see)); r.fillStyle = r.strokeStyle = fill; r.lineWidth = hem * k; r.lineJoin = 'round'; r.stroke(); r.fill(); if (edge) { const [a, b] = [see(pts[0]), see(pts[1])]; r.strokeStyle = edge; r.lineWidth = 1.1 * k; r.beginPath(); r.moveTo(...a); r.lineTo(...b); r.stroke(); } }]);
  if (p.gear > 0) { const fold = (1 - p.gear) * 1.5, len = 8 * Math.min(1, p.gear * 2 + .2); for (const [x, z] of [[NOSE, 0], [MAIN, -9], [MAIN, 9]]) {
    const top = [x, -5, z], reach = len + 2, foot = z ? [x, -5 - reach * Math.cos(fold), z - Math.sign(z) * reach * Math.sin(fold)] : [x + reach * Math.sin(fold), -5 - reach * Math.cos(fold), 0], wf = world(foot), low = 2.4 - p.y; if (wf[1] < low) wf[1] = low;
    parts.push([depth(top) + 30, () => { const a = see(top), b = flat(wf); r.strokeStyle = P.night ? P['jet-2'] : P['ink-3']; r.lineWidth = 1.8 * k; r.beginPath(); r.moveTo(...a); r.lineTo(...b); r.stroke(); r.fillStyle = P.night ? '#060908' : P.ink; for (const w of z ? [-3, 3] : [0]) { r.beginPath(); r.ellipse(b[0] + w * cy * k, b[1] - w * sy * RISE * k, Math.max(1.1, 2.4 * Math.abs(cy)) * k, 2.4 * k, 0, 0, 7); r.fill(); } }]);
  } }
  for (const side of [-1, 1]) {
    const wing = [[15, -3.5, side * 5], [-17, .6, side * 58], [-26, .6, side * 58], [-9, -3.5, side * 5]]; plate(wing, P['jet-2'], P.jet);
    if (p.dump > .05) plate([[-1, -2.6, side * 12], [-10, -.8, side * 34], [-13, -.8 + 4 * p.dump, side * 34], [-5, -2.6 + 4 * p.dump, side * 12]], P.jet, 0, .4);
    plate([[-46, 3.4, side * 3], [-62, 4.6, side * 22], [-68, 4.6, side * 22], [-58, 3.4, side * 2]], P['jet-2']);
    parts.push([depth([12, -9.5, side * 20]), () => { const a = see([2, -9.6, side * 20]), b = see([17, -9.6, side * 20]), turn = Math.atan2(b[1] - a[1], b[0] - a[0]); r.strokeStyle = tone; r.lineCap = 'round'; r.lineWidth = 7 * k; r.beginPath(); r.moveTo(...a); r.lineTo(...b); r.stroke(); r.lineCap = 'butt';
      const front = -(sy * FLAT * cp) + sp * RISE; if (front > .12) { const mouth = see([19.6, -9.6, side * 20]); r.fillStyle = P.night ? '#0C1511' : '#22332A'; r.beginPath(); r.ellipse(mouth[0], mouth[1], 2.9 * k * front, 2.9 * k, turn, 0, 7); r.fill(); } }]);
  }
  plate([[-37, 6.2, 0], [-52, 27, 0], [-61.5, 28, 0], [-57, 5.6, 0]], tone, 0, 1.8);
  parts.push([0, () => {
    const body = new Path2D(), dots = HULL.map(([x, y, rad]) => [...see([x, y, 0]), rad * k]);
    dots.forEach(([x, y, rad], i) => { body.moveTo(x + rad, y); body.arc(x, y, rad, 0, Math.PI * 2); if (!i) return; const [x0, y0, r0] = dots[i - 1], l = Math.hypot(x - x0, y - y0); if (l < .05) return; const nx = -(y - y0) / l, ny = (x - x0) / l; body.moveTo(x0 - nx * r0, y0 - ny * r0); body.lineTo(x - nx * rad, y - ny * rad); body.lineTo(x + nx * rad, y + ny * rad); body.lineTo(x0 + nx * r0, y0 + ny * r0); body.closePath(); });
    r.fillStyle = P.jet; r.fill(body); r.save(); r.clip(body); r.fillStyle = P['jet-2']; r.beginPath();
    for (const side of [-1, 1]) for (let i = 1; i < HULL.length; i++) { const rim = ([x, y, rad]) => [x, y - rad * .45, side * rad * .893], a = rim(HULL[i - 1]), b = rim(HULL[i]), slope = (HULL[i][2] - HULL[i - 1][2]) / (b[0] - a[0]), n = world([-slope, -.45, side * .893]); if (n[1] * RISE - n[2] * FLAT < 0) continue; const [ax, ay] = see(a), [bx, by] = see(b), low = 16 * k, flip = bx < ax; r.moveTo(ax, ay); flip ? (r.lineTo(ax, ay + low), r.lineTo(bx, by + low), r.lineTo(bx, by)) : (r.lineTo(bx, by), r.lineTo(bx, by + low), r.lineTo(ax, ay + low)); r.closePath(); }
    r.fill(); r.restore(); r.fillStyle = P.night ? '#1C2A22' : '#3F5647';
    for (const [side, ...pane] of PANES) { const pts = pane.map(see); if (facing(pts) * side < 0) continue; trace(pts); r.fill(); }
  }]);
  parts.sort((a, b) => b[0] - a[0]).forEach(([, draw]) => draw());
  const blink = (clock * .9 + p.n * .23) % 1, dot = (q, fill, size) => { const [x, y] = see(q); r.fillStyle = fill; r.beginPath(); r.arc(x, y, size * k, 0, 7); r.fill(); };
  if (blink < .07) for (const side of [-1, 1]) dot([-22, .8, side * 58], P.night ? '#fff' : P.sage, 1.7); if ((blink + .5) % 1 < .12) dot([-2, 7.6, 0], P.fail, 2);
  return [ox, oy];
}
const words = p => p.phase === 'final' ? ['landing', P['ink-2']] : p.phase === 'rollout' || p.phase === 'off' ? [`passed in ${p.took} s`, P.pass] : p.phase === 'taxi' ? ['next in line', P['ink-2']] : p.phase === 'hold' ? [p.after ? `waiting for ${p.after}` : 'next in line', P.wait] : p.phase === 'lineup' && p.after ? [`waiting for ${p.after}`, P.wait] : p.phase === 'lineup' || p.phase === 'roll' ? ['core free, go', P.run] : ['running', P.run];
function label(p, [x, y]) {
  if (p.tag <= 0) return;
  const [state, tone] = words(p), size = K < .8 ? 11.5 : 13, high = p.up === 1; r.globalAlpha = p.tag;
  const tx = high ? x + 6 : x - 44 * K, ty = high ? y - 54 * K - 16 : GY + 40 * K;
  if (high) { r.strokeStyle = P['ink-3']; r.lineWidth = 1; r.beginPath(); r.moveTo(x - 4, y - 14 * K); r.lineTo(tx - 6, ty + 12); r.stroke(); }
  r.textAlign = 'left'; r.textBaseline = 'middle'; stamp(r, p.lang, tx, ty - 9, size, high || P.night ? P['a' + p.n] : P.ink);
  r.font = `600 ${size}px Inter, system-ui, sans-serif`; r.fillStyle = P.ink; r.fillText(p.file, tx + across(p.lang, size) + 6, ty - 8.5);
  r.font = `500 ${size - .5}px Inter, system-ui, sans-serif`; r.fillStyle = high || P.night ? tone : P.ink; r.fillText(state, tx, ty + 9); r.globalAlpha = 1;
}
const STARS = Array.from({ length: 70 }, (_, i) => [(i * .61803 + .13) % 1, (i * .75488 + .4) % 1 * .6, .4 + (i * 7 % 10) / 14]);
function view() {
  r.clearRect(0, 0, fw, fh); const hz = GY - 58 * K;
  const air = r.createLinearGradient(0, 0, 0, hz); air.addColorStop(0, P.ground + '00'); air.addColorStop(.22, P.ground + '00'); air.addColorStop(.5, P.ground); air.addColorStop(1, P.dusk); r.fillStyle = air; r.fillRect(0, 0, fw, hz + 2);
  if (P.night) for (const [sx, sy, sz] of STARS) { r.globalAlpha = .16 + .16 * Math.sin(clock * .7 + sx * 40) ** 2; r.fillStyle = P.ink; r.beginPath(); r.arc(sx * fw, sy * fh, sz, 0, 7); r.fill(); } r.globalAlpha = 1;
  const slide = (v, x, w) => ((x + clock * v) % (fw + w) + fw + w) % (fw + w) - w;
  mist(slide(3, fw * .62, 420), hz - 330 * K, 1.1 * K, 0, P.cloud, .8); mist(slide(2, fw * .2, 420), hz - 235 * K, .8 * K, 1, P.cloud, .7); mist(slide(2.4, fw * .92, 420), hz - 190 * K, .7 * K, 2, P.cloud, .7);
  for (const [amp, base, seed2, fill] of [[34, 26, 0, P.hill], [18, 10, 3, P['hill-2']]]) { r.beginPath(); r.moveTo(0, hz + 2); for (let x = 0; x <= fw + 20; x += 20) { const u = x / K / 210 + seed2; r.lineTo(x, hz - (base + amp * (.5 + .32 * Math.sin(u) + .18 * Math.sin(u * 2.3 + 1))) * K); } r.lineTo(fw + 20, hz + 2); r.closePath(); r.fillStyle = fill; r.fill(); }
  const tx = fw * .79, u = K * .9; r.fillStyle = P.land; r.fillRect(0, hz, fw, fh - hz);
  if (P.night) { const sway = Math.cos(clock * .52), g3 = r.createLinearGradient(tx, 0, tx + sway * 620 * u, 0); if (Math.abs(sway) > .03) { g3.addColorStop(0, 'rgba(168,213,162,.30)'); g3.addColorStop(1, 'rgba(168,213,162,0)'); poly([[tx, hz - 103 * u], [tx + sway * 620 * u, hz - 146 * u], [tx + sway * 620 * u, hz - 74 * u]], g3); } }
  const wall = P.night ? P.land : P['line-2'], lit = P.night ? P.glass : P.jet;
  poly([[tx - 7 * u, hz + 2], [tx - 4.500 * u, hz - 74 * u], [tx + 4.500 * u, hz - 74 * u], [tx + 7 * u, hz + 2]], wall); bar(tx - 15 * u, hz - 80 * u, 30 * u, 7 * u, wall, 2); poly([[tx - 13 * u, hz - 80 * u], [tx - 18 * u, hz - 97 * u], [tx + 18 * u, hz - 97 * u], [tx + 13 * u, hz - 80 * u]], lit); bar(tx - 19 * u, hz - 101 * u, 38 * u, 5 * u, wall, 2); bar(tx - 1, hz - 122 * u, 2, 22 * u, wall, 1);
  bar(tx - 292 * u, hz - 27 * u, 262 * u, 30 * u, wall, 4); bar(tx - 230 * u, hz - 36 * u, 120 * u, 14 * u, wall, 4); for (let i = 0; i < 19; i++) bar(tx - (282 - i * 13) * u, hz - 17 * u, 8 * u, 6 * u, lit, 1.5);
  bar(-20, GY - 47 * K, fw + 40, 13 * K, P.tarmac, 0); bar(U * .05 * K, GY - 8 * K, U * .92 * K, 24 * K, P.tarmac, 5);
  for (const s of strips) poly(s.edge.map(([x, z]) => [x * K, ground(z)]), P.tarmac);
  r.strokeStyle = P.paint; r.lineWidth = 1.2 * K; r.globalAlpha = .6; r.beginPath(); r.moveTo(-20, ground(FAR)); r.lineTo(fw + 20, ground(FAR)); for (const s of strips) s.middle.forEach(([x, z], i) => r[i ? 'lineTo' : 'moveTo'](x * K, ground(z))); r.stroke(); r.globalAlpha = 1;
  { const [x, z] = spot.out.at(spot.hold + 7), [x2, z2] = spot.out.at(spot.hold + 8), nx = -(z2 - z) * 23, nz = (x2 - x) * 23; r.strokeStyle = P.paint; r.lineWidth = 2 * K; for (const d of [0, 6]) { r.beginPath(); r.moveTo((x + nx + (x2 - x) * d) * K, ground(z + nz + (z2 - z) * d)); r.lineTo((x - nx + (x2 - x) * d) * K, ground(z - nz + (z2 - z) * d)); r.stroke(); } }
  for (let x = U * .05 + 90; x < U * .95; x += 58) bar(x * K, GY + 2.500 * K, 28 * K, 2.500 * K, P.paint, 1); for (let i = 0; i < 4; i++) bar((U * .05 + 14) * K, GY + (-4.500 + i * 5) * K, 34 * K, 2.600 * K, P.paint, 1);
  const inbound = planes.find(p => p.phase === 'final'), head = (clock * 1.5 % 1) * 24;
  for (let i = 0, x = U * .05 + 8; x < U * .97; x += 38, i++) { const run = inbound && i < 24 ? Math.max(0, 1 - Math.abs(head - i) / 2.500) : 0; r.fillStyle = P.night ? P.glass : P.jet; r.globalAlpha = .5 + .5 * run; for (const ly of [-9.500, 17.500]) { if (ly < 0 && strips.some(s => s.open(x))) continue; r.beginPath(); r.arc(x * K, GY + ly * K, (1.5 + run * 1.500) * Math.max(K, .8), 0, 7); r.fill(); } } r.globalAlpha = 1;
  for (const p of planes) if (p.wake.length > 2) { r.strokeStyle = P.night ? P.jet : '#fff'; r.lineCap = 'round'; r.lineWidth = 2 * K; for (let i = 3; i < p.wake.length; i += 3) { r.globalAlpha = .34 * (i / p.wake.length) ** 2; r.beginPath(); r.moveTo(p.wake[i - 3][0] * K, GY - (p.wake[i - 3][1] + 10) * K); r.lineTo(p.wake[i][0] * K, GY - (p.wake[i][1] + 10) * K); r.stroke(); } r.globalAlpha = 1; }
  const seats = [...planes].sort((a, b) => b.z - a.z).map(p => [p, jet(p)]);
  for (const q of puffs) { const t = (clock - q.at) / 1.9; if (t < 0) continue; const slow = 1 - (1 - t) ** 3, w = q.w * (1 + slow * 1.7), h = q.h * (1 + slow * 1.1); r.globalAlpha = .42 * Math.min(1, t * 14) * (1 - t) ** 1.4; bar((q.x + slow * q.go - w / 2) * K, GY + (q.y - h - slow * q.up) * K, w * K, h * K, P.night ? P['jet-2'] : '#fff'); r.globalAlpha = 1; }
  mist(-70 * K, GY - 205 * K, .95 * K, 0, P['cloud-2'], 1); mist(fw - 215 * K, GY - 330 * K, 1.15 * K, 2, P['cloud-2'], 1);
  seats.forEach(([p, at]) => label(p, at));
}
let fieldSeen = false, before = 0, opened = false, watched = 0;
function open() { if (opened) return; opened = true; const h = book('out', spot.hold - 70); book('in', -60); h.after = planes[1].file; }
const loop = t => {
  const dt = Math.min((t - before) / 1000, .05); before = t;
  if (trip.on && !paused && dt > 0 && (Math.abs(trip.aim - trip.at) > .4 || Math.abs(trip.turn) < 0)) place(dt);
  sky(paused ? 0 : dt);
  if (fieldSeen && !paused && dt > 0) { watched += dt; if (!opened && (!trip.on || trip.done > .93 || watched > 2.5)) open(); fly(dt); view(); }
  requestAnimationFrame(loop);
};
sky(0); paint(); fit(); plot();
if (still) { addEventListener('scroll', () => sky(0), { passive: true }); open(); for (let i = 0; i < 40 * 11; i++) fly(1 / 40); view(); trip.on && (trip.jet.style.display = 'none', trip.wakes.forEach(w => { w.style.display = 'none'; })); }
else {
  new IntersectionObserver(e => { fieldSeen = e[0].isIntersecting; }).observe(land); requestAnimationFrame(loop);
  addEventListener('scroll', () => trip.on && aim(), { passive: true });
}
new ResizeObserver(() => { fit(); plot(); view(); }).observe(main);
repaint.push(() => { paint(); view(); });
document.fonts?.ready.then(() => { plot(); view(); });
