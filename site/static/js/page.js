const $ = (s, r = document) => r.querySelector(s), $$ = (s, r = document) => [...r.querySelectorAll(s)];
const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
const root = document.documentElement, dusk = matchMedia('(prefers-color-scheme: dark)'), repaint = [];
const night = () => (root.dataset.theme ?? (dusk.matches ? 'dark' : 'light')) === 'dark';
let seed = 7;
const rnd = () => ((seed = (seed * 16807) % 2147483647) - 1) / 2147483646;
const pick = list => list[Math.floor(rnd() * list.length)];

/* A canvas takes a plain colour, and a custom property still reads as its light-dark() pair. */
const probe = document.body.appendChild(document.createElement('i')); probe.hidden = true;
const tone = k => { probe.style.color = `var(--${k})`; return '#' + getComputedStyle(probe).color.match(/[\d.]+/g).slice(0, 3).map(v => (+v).toString(16).padStart(2, '0')).join(''); };

/* languages */
const ICONS = {"go": "M1.811 10.231c-.047 0-.058-.023-.035-.059l.246-.315c.023-.035.081-.058.128-.058h4.172c.046 0 .058.035.035.07l-.199.303c-.023.036-.082.07-.117.07zM.047 11.306c-.047 0-.059-.023-.035-.058l.245-.316c.023-.035.082-.058.129-.058h5.328c.047 0 .07.035.058.07l-.093.28c-.012.047-.058.07-.105.07zm2.828 1.075c-.047 0-.059-.035-.035-.07l.163-.292c.023-.035.07-.07.117-.07h2.337c.047 0 .07.035.07.082l-.023.28c0 .047-.047.082-.082.082zm12.129-2.36c-.736.187-1.239.327-1.963.514-.176.046-.187.058-.34-.117-.174-.199-.303-.327-.548-.444-.737-.362-1.45-.257-2.115.175-.795.514-1.204 1.274-1.192 2.22.011.935.654 1.706 1.577 1.835.795.105 1.46-.175 1.987-.77.105-.13.198-.27.315-.434H10.47c-.245 0-.304-.152-.222-.35.152-.362.432-.97.596-1.274a.315.315 0 01.292-.187h4.253c-.023.316-.023.631-.07.947a4.983 4.983 0 01-.958 2.29c-.841 1.11-1.94 1.8-3.33 1.986-1.145.152-2.209-.07-3.143-.77-.865-.655-1.356-1.52-1.484-2.595-.152-1.274.222-2.419.993-3.424.83-1.086 1.928-1.776 3.272-2.02 1.098-.2 2.15-.07 3.096.571.62.41 1.063.97 1.356 1.648.07.105.023.164-.117.2m3.868 6.461c-1.064-.024-2.034-.328-2.852-1.029a3.665 3.665 0 01-1.262-2.255c-.21-1.32.152-2.489.947-3.529.853-1.122 1.881-1.706 3.272-1.95 1.192-.21 2.314-.095 3.33.595.923.63 1.496 1.484 1.648 2.605.198 1.578-.257 2.863-1.344 3.962-.771.783-1.718 1.273-2.805 1.495-.315.06-.63.07-.934.106zm2.78-4.72c-.011-.153-.011-.27-.034-.387-.21-1.157-1.274-1.81-2.384-1.554-1.087.245-1.788.935-2.045 2.033-.21.912.234 1.835 1.075 2.21.643.28 1.285.244 1.905-.07.923-.48 1.425-1.228 1.484-2.233z", "typescript": "M1.125 0C.502 0 0 .502 0 1.125v21.75C0 23.498.502 24 1.125 24h21.75c.623 0 1.125-.502 1.125-1.125V1.125C24 .502 23.498 0 22.875 0zm17.363 9.75c.612 0 1.154.037 1.627.111a6.38 6.38 0 0 1 1.306.34v2.458a3.95 3.95 0 0 0-.643-.361 5.093 5.093 0 0 0-.717-.26 5.453 5.453 0 0 0-1.426-.2c-.3 0-.573.028-.819.086a2.1 2.1 0 0 0-.623.242c-.17.104-.3.229-.393.374a.888.888 0 0 0-.14.49c0 .196.053.373.156.529.104.156.252.304.443.444s.423.276.696.41c.273.135.582.274.926.416.47.197.892.407 1.266.628.374.222.695.473.963.753.268.279.472.598.614.957.142.359.214.776.214 1.253 0 .657-.125 1.21-.373 1.656a3.033 3.033 0 0 1-1.012 1.085 4.38 4.38 0 0 1-1.487.596c-.566.12-1.163.18-1.79.18a9.916 9.916 0 0 1-1.84-.164 5.544 5.544 0 0 1-1.512-.493v-2.63a5.033 5.033 0 0 0 3.237 1.2c.333 0 .624-.03.872-.09.249-.06.456-.144.623-.25.166-.108.29-.234.373-.38a1.023 1.023 0 0 0-.074-1.089 2.12 2.12 0 0 0-.537-.5 5.597 5.597 0 0 0-.807-.444 27.72 27.72 0 0 0-1.007-.436c-.918-.383-1.602-.852-2.053-1.405-.45-.553-.676-1.222-.676-2.005 0-.614.123-1.141.369-1.582.246-.441.58-.804 1.004-1.089a4.494 4.494 0 0 1 1.47-.629 7.536 7.536 0 0 1 1.77-.201zm-15.113.188h9.563v2.166H9.506v9.646H6.789v-9.646H3.375z", "python": "M14.25.18l.9.2.73.26.59.3.45.32.34.34.25.34.16.33.1.3.04.26.02.2-.01.13V8.5l-.05.63-.13.55-.21.46-.26.38-.3.31-.33.25-.35.19-.35.14-.33.1-.3.07-.26.04-.21.02H8.77l-.69.05-.59.14-.5.22-.41.27-.33.32-.27.35-.2.36-.15.37-.1.35-.07.32-.04.27-.02.21v3.06H3.17l-.21-.03-.28-.07-.32-.12-.35-.18-.36-.26-.36-.36-.35-.46-.32-.59-.28-.73-.21-.88-.14-1.05-.05-1.23.06-1.22.16-1.04.24-.87.32-.71.36-.57.4-.44.42-.33.42-.24.4-.16.36-.1.32-.05.24-.01h.16l.06.01h8.16v-.83H6.18l-.01-2.75-.02-.37.05-.34.11-.31.17-.28.25-.26.31-.23.38-.2.44-.18.51-.15.58-.12.64-.1.71-.06.77-.04.84-.02 1.27.05zm-6.3 1.98l-.23.33-.08.41.08.41.23.34.33.22.41.09.41-.09.33-.22.23-.34.08-.41-.08-.41-.23-.33-.33-.22-.41-.09-.41.09zm13.09 3.95l.28.06.32.12.35.18.36.27.36.35.35.47.32.59.28.73.21.88.14 1.04.05 1.23-.06 1.23-.16 1.04-.24.86-.32.71-.36.57-.4.45-.42.33-.42.24-.4.16-.36.09-.32.05-.24.02-.16-.01h-8.22v.82h5.84l.01 2.76.02.36-.05.34-.11.31-.17.29-.25.25-.31.24-.38.2-.44.17-.51.15-.58.13-.64.09-.71.07-.77.04-.84.01-1.27-.04-1.07-.14-.9-.2-.73-.25-.59-.3-.45-.33-.34-.34-.25-.34-.16-.33-.1-.3-.04-.25-.02-.2.01-.13v-5.34l.05-.64.13-.54.21-.46.26-.38.3-.32.33-.24.35-.2.35-.14.33-.1.3-.06.26-.04.21-.02.13-.01h5.84l.69-.05.59-.14.5-.21.41-.28.33-.32.27-.35.2-.36.15-.36.1-.35.07-.32.04-.28.02-.21V6.07h2.09l.14.01zm-6.47 14.25l-.23.33-.08.41.08.41.23.33.33.23.41.08.41-.08.33-.23.23-.33.08-.41-.08-.41-.23-.33-.33-.23-.41-.08-.41.08z", "rust": "M23.8346 11.7033l-1.0073-.6236a13.7268 13.7268 0 00-.0283-.2936l.8656-.8069a.3483.3483 0 00-.1154-.578l-1.1066-.414a8.4958 8.4958 0 00-.087-.2856l.6904-.9587a.3462.3462 0 00-.2257-.5446l-1.1663-.1894a9.3574 9.3574 0 00-.1407-.2622l.49-1.0761a.3437.3437 0 00-.0274-.3361.3486.3486 0 00-.3006-.154l-1.1845.0416a6.7444 6.7444 0 00-.1873-.2268l.2723-1.153a.3472.3472 0 00-.417-.4172l-1.1532.2724a14.0183 14.0183 0 00-.2278-.1873l.0415-1.1845a.3442.3442 0 00-.49-.328l-1.076.491c-.0872-.0476-.1742-.0952-.2623-.1407l-.1903-1.1673A.3483.3483 0 0016.256.955l-.9597.6905a8.4867 8.4867 0 00-.2855-.086l-.414-1.1066a.3483.3483 0 00-.5781-.1154l-.8069.8666a9.2936 9.2936 0 00-.2936-.0284L12.2946.1683a.3462.3462 0 00-.5892 0l-.6236 1.0073a13.7383 13.7383 0 00-.2936.0284L9.9803.3374a.3462.3462 0 00-.578.1154l-.4141 1.1065c-.0962.0274-.1903.0567-.2855.086L7.744.955a.3483.3483 0 00-.5447.2258L7.009 2.348a9.3574 9.3574 0 00-.2622.1407l-1.0762-.491a.3462.3462 0 00-.49.328l.0416 1.1845a7.9826 7.9826 0 00-.2278.1873L3.8413 3.425a.3472.3472 0 00-.4171.4171l.2713 1.1531c-.0628.075-.1255.1509-.1863.2268l-1.1845-.0415a.3462.3462 0 00-.328.49l.491 1.0761a9.167 9.167 0 00-.1407.2622l-1.1662.1894a.3483.3483 0 00-.2258.5446l.6904.9587a13.303 13.303 0 00-.087.2855l-1.1065.414a.3483.3483 0 00-.1155.5781l.8656.807a9.2936 9.2936 0 00-.0283.2935l-1.0073.6236a.3442.3442 0 000 .5892l1.0073.6236c.008.0982.0182.1964.0283.2936l-.8656.8079a.3462.3462 0 00.1155.578l1.1065.4141c.0273.0962.0567.1914.087.2855l-.6904.9587a.3452.3452 0 00.2268.5447l1.1662.1893c.0456.088.0922.1751.1408.2622l-.491 1.0762a.3462.3462 0 00.328.49l1.1834-.0415c.0618.0769.1235.1528.1873.2277l-.2713 1.1541a.3462.3462 0 00.4171.4161l1.153-.2713c.075.0638.151.1255.2279.1863l-.0415 1.1845a.3442.3442 0 00.49.327l1.0761-.49c.087.0486.1741.0951.2622.1407l.1903 1.1662a.3483.3483 0 00.5447.2268l.9587-.6904a9.299 9.299 0 00.2855.087l.414 1.1066a.3452.3452 0 00.5781.1154l.8079-.8656c.0972.0111.1954.0203.2936.0294l.6236 1.0073a.3472.3472 0 00.5892 0l.6236-1.0073c.0982-.0091.1964-.0183.2936-.0294l.8069.8656a.3483.3483 0 00.578-.1154l.4141-1.1066a8.4626 8.4626 0 00.2855-.087l.9587.6904a.3452.3452 0 00.5447-.2268l.1903-1.1662c.088-.0456.1751-.0931.2622-.1407l1.0762.49a.3472.3472 0 00.49-.327l-.0415-1.1845a6.7267 6.7267 0 00.2267-.1863l1.1531.2713a.3472.3472 0 00.4171-.416l-.2713-1.1542c.0628-.0749.1255-.1508.1863-.2278l1.1845.0415a.3442.3442 0 00.328-.49l-.49-1.076c.0475-.0872.0951-.1742.1407-.2623l1.1662-.1893a.3483.3483 0 00.2258-.5447l-.6904-.9587.087-.2855 1.1066-.414a.3462.3462 0 00.1154-.5781l-.8656-.8079c.0101-.0972.0202-.1954.0283-.2936l1.0073-.6236a.3442.3442 0 000-.5892zm-6.7413 8.3551a.7138.7138 0 01.2986-1.396.714.714 0 11-.2997 1.396zm-.3422-2.3142a.649.649 0 00-.7715.5l-.3573 1.6685c-1.1035.501-2.3285.7795-3.6193.7795a8.7368 8.7368 0 01-3.6951-.814l-.3574-1.6684a.648.648 0 00-.7714-.499l-1.473.3158a8.7216 8.7216 0 01-.7613-.898h7.1676c.081 0 .1356-.0141.1356-.088v-2.536c0-.074-.0536-.0881-.1356-.0881h-2.0966v-1.6077h2.2677c.2065 0 1.1065.0587 1.394 1.2088.0901.3533.2875 1.5044.4232 1.8729.1346.413.6833 1.2381 1.2685 1.2381h3.5716a.7492.7492 0 00.1296-.0131 8.7874 8.7874 0 01-.8119.9526zM6.8369 20.024a.714.714 0 11-.2997-1.396.714.714 0 01.2997 1.396zM4.1177 8.9972a.7137.7137 0 11-1.304.5791.7137.7137 0 011.304-.579zm-.8352 1.9813l1.5347-.6824a.65.65 0 00.33-.8585l-.3158-.7147h1.2432v5.6025H3.5669a8.7753 8.7753 0 01-.2834-3.348zm6.7343-.5437V8.7836h2.9601c.153 0 1.0792.1772 1.0792.8697 0 .575-.7107.7815-1.2948.7815zm10.7574 1.4862c0 .2187-.008.4363-.0243.651h-.9c-.09 0-.1265.0586-.1265.1477v.413c0 .973-.5487 1.1846-1.0296 1.2382-.4576.0517-.9648-.1913-1.0275-.4717-.2704-1.5186-.7198-1.8436-1.4305-2.4034.8817-.5599 1.799-1.386 1.799-2.4915 0-1.1936-.819-1.9458-1.3769-2.3153-.7825-.5163-1.6491-.6195-1.883-.6195H5.4682a8.7651 8.7651 0 014.907-2.7699l1.0974 1.151a.648.648 0 00.9182.0213l1.227-1.1743a8.7753 8.7753 0 016.0044 4.2762l-.8403 1.8982a.652.652 0 00.33.8585l1.6178.7188c.0283.2875.0425.577.0425.8717zm-9.3006-9.5993a.7128.7128 0 11.984 1.0316.7137.7137 0 01-.984-1.0316zm8.3389 6.71a.7107.7107 0 01.9395-.3625.7137.7137 0 11-.9405.3635z", "kotlin": "M24 24H0V0h24L12 12Z"};
const LANG = {
  go: { icon: 'go', wide: 1.55, file: n => `${n}_test.go` },
  ts: { icon: 'typescript', file: n => `${n.replaceAll('_', '-')}.test.ts` },
  py: { icon: 'python', file: n => `test_${n}.py` },
  kt: { icon: 'kotlin', file: n => `${n.split('_').map(w => w[0].toUpperCase() + w.slice(1)).join('')}Test.kt` },
  rs: { icon: 'rust', file: n => `${n}.rs` },
};
for (const l of Object.values(LANG)) { l.d = ICONS[l.icon]; l.path = new Path2D(l.d); }
const glyph = lang => `<svg viewBox="0 0 24 24"${LANG[lang].wide ? ' class="wide"' : ''} aria-hidden="true"><path d="${LANG[lang].d}"/></svg>`;
const across = (lang, size) => size * (LANG[lang].wide || 1);
const stamp = (c, lang, x, y, size, colour) => { size = across(lang, size); c.save(); c.translate(x, y - size / 2); c.scale(size / 24, size / 24); c.fillStyle = colour; c.fill(LANG[lang].path); c.restore(); };

/* the machine */
const CORES = 8, WORKERS = 8, SPEED = 58;
const CREW = [
  { name: 'Claude Code', what: 'orders-api', cmd: 'go test ./...', lang: 'go' },
  { name: 'Codex', what: 'storefront', cmd: 'npm test', lang: 'ts' },
  { name: 'Claude Code', what: 'billing', cmd: 'pytest', lang: 'py' },
  { name: 'CI job', what: 'mobile app', cmd: './gradlew test', lang: 'kt' },
  { name: 'Codex', what: 'thumbnails', cmd: 'cargo test', lang: 'rs' },
];
const TESTS = ['login', 'refunds', 'time_zones', 'leap_years', 'emoji_names', 'empty_cart', 'retries', 'search', 'invoices', 'two_tabs', 'slow_network', 'dates', 'uploads', 'permissions', 'long_names', 'rounding', 'webhooks', 'dark_mode', 'undo', 'exports', 'rate_limits', 'bad_input', 'passwords', 'sorting', 'the_weird_one'];
const BUSY_WITH = ['reading your code', 'writing a fix', 'reading the docs', 'renaming things', 'thinking it over'];
let now = 0, mode = 'tower', gaming = false, away = false, paused = false;
let agents = [], jobs = [], keys = [], crowdFails = 0, flights = [];

const suite = agent => {
  agent.left = Array.from({ length: 20 + Math.floor(rnd() * 14) }, () => ({ name: LANG[agent.lang].file(pick(TESTS)), work: 1.1 + rnd() ** 1.6 * 5.4 })).sort((a, b) => b.work - a.work);
  agent.total = agent.left.length; agent.done = 0; agent.failed = 0; agent.rest = 0;
};
const join = () => { const a = { id: agents.length, ...CREW[agents.length] }; suite(a); agents.push(a); };
const running = () => jobs.filter(j => !j.end);
const allowed = () => (gaming ? CORES / 4 : away ? CORES : CORES - 1);

function start(agent, core) {
  const t = agent.left.shift(), mates = jobs.filter(j => !j.end && j.core === core);
  let row = 0; while (mates.some(m => m.row === row)) row++;
  const job = { agent: agent.id, name: t.name, lang: agent.lang, left: t.work, core, row, most: mates.length + 1, start: now, end: 0 };
  mates.forEach(m => { m.most = Math.max(m.most, mates.length + 1); });
  jobs.push(job); flights.push({ agent: agent.id, core, at: now });
}
function step(dt) {
  now += dt;
  const live = running(), load = Array(CORES).fill(0);
  live.forEach(j => load[j.core]++);
  const squeeze = mode === 'tower' && live.length > allowed() ? allowed() / live.length : 1;
  for (const j of live) {
    j.left -= dt * squeeze * (load[j.core] > 1 ? .9 / load[j.core] : 1);
    if (j.left <= 0) {
      j.end = now; const a = agents[j.agent]; load[j.core]--;
      if (!a) continue;
      a.done++;
      if (j.most > 1 && rnd() < .08) { j.failed = true; a.failed++; crowdFails++; }
      if (a.done === a.total) { a.rest = now + 2.5 + rnd() * 3.5; a.mood = pick(BUSY_WITH); }
    }
  }
  agents.forEach(a => { if (a.rest && now > a.rest) suite(a); });
  if (mode === 'tower') {
    for (let guard = 0; guard < 4; guard++) {
      const busy = running(), mine = id => busy.filter(j => j.agent === id).length;
      const next = agents.filter(a => a.left.length).sort((a, b) => mine(a.id) - mine(b.id))[0];
      if (!next || busy.length >= allowed()) break;
      let core = away ? 0 : 1; while (core < CORES && busy.some(j => j.core === core)) core++;
      if (core >= CORES) break;
      start(next, core);
    }
  } else {
    for (const a of agents) {
      let mine = running().filter(j => j.agent === a.id).length;
      while (mine < WORKERS && a.left.length) {
        const l = Array(CORES).fill(0); running().forEach(j => l[j.core]++);
        const low = Math.min(...l), free = l.flatMap((n, i) => (n === low ? [i] : []));
        start(a, pick(free)); mine++;
      }
    }
  }
  const crowded = running().filter(j => j.core === 0).length;
  const key = keys[keys.length - 1];
  if (!away && (!key || (now - key.at) * SPEED > key.w + 7) && rnd() < dt * (crowded ? 1.1 : 6.5)) keys.push({ at: now, w: 2 + rnd() * 7 });
  jobs = jobs.filter(j => !j.end || (now - j.end) * SPEED < 2600);
  keys = keys.filter(k => (now - k.at) * SPEED < 2600);
  flights = flights.filter(f => now - f.at < .3);
}

/* drawing */
const canvas = $('#sky'), g = canvas.getContext('2d');
let W = 0, H = 0, C = {};
const colours = () => { for (const k of ['scope', 'ground', 'lane', 'line', 'line-2', 'ink', 'ink-2', 'ink-3', 'fail', 'sage', 'idle', 'a0', 'a1', 'a2', 'a3', 'a4', 'on-a', 'surface']) C[k] = tone(k); };
const small = () => W < 720;
function box() {
  const s = small(), gut = s ? 16 : 22, pitch = s ? 33 : 42, top = s ? 74 : 2;
  return { s, gut, pitch, h: pitch - (s ? 4 : 5), top, x0: s ? gut + 4 : gut + 222, height: top + pitch * CORES + (s ? 10 : 14) };
}
function size() {
  W = canvas.parentElement.clientWidth; const b = box(), d = Math.min(devicePixelRatio || 1, 2);
  H = b.height; canvas.style.height = H + 'px'; canvas.width = W * d; canvas.height = H * d; g.setTransform(d, 0, 0, d, 0, 0);
}
const slab = (x, y, w, h, r) => { g.beginPath(); g.roundRect(x, y, Math.max(w, 1), h, Math.min(r, h / 2, Math.max(w, 1) / 2)); };
const text = (t, x, y, font, colour, align = 'left') => { g.font = font; g.fillStyle = colour; g.textAlign = align; g.textBaseline = 'middle'; g.fillText(t, x, y); };
function crewSpot(b, i) {
  if (b.s) { const w = (W - 2 * b.gut) / Math.max(agents.length, 3); return { x: b.gut + i * w, y: 4, w: w - 10 }; }
  return { x: b.gut, y: b.top + 2 + i * ((b.pitch * CORES) / 5), w: 184 };
}
function draw() {
  const b = box(), wild = mode === 'wild', far = W - b.x0;
  g.clearRect(0, 0, W, H);
  const live = running(), stuck = wild && live.some(j => j.core === 0);
  for (let c = 0; c < CORES; c++) {
    const y = b.top + c * b.pitch, taken = live.some(j => j.core === c), yours = !wild && !away && (c === 0 || (gaming && c > allowed() && !taken));
    g.globalAlpha = yours ? .55 : 1; g.fillStyle = C.lane; slab(b.x0, y, far + 20, b.h, 7); g.fill(); g.globalAlpha = 1;
    if (yours && c > 0) {
      g.save(); slab(b.x0, y, far + 20, b.h, 7); g.clip(); g.strokeStyle = C.line; g.lineWidth = 1.5;
      for (let x = b.x0 - 20 + ((now * 20) % 16); x < W; x += 16) { g.beginPath(); g.moveTo(x, y + b.h); g.lineTo(x + b.h, y); g.stroke(); }
      g.restore();
    }
  }
  const font = `500 ${b.s ? 11.5 : 13}px Inter, system-ui, sans-serif`, isz = b.s ? 13 : 16;
  for (const j of jobs) {
    const y0 = b.top + j.core * b.pitch, rows = j.most > 1 ? Math.max(j.most, 2) : 1, h = b.h / rows, y = y0 + (j.row % rows) * h;
    const x1 = b.x0 + (j.end ? (now - j.end) * SPEED : 0), x2 = b.x0 + (now - j.start) * SPEED;
    if (x1 > W) continue;
    const w = Math.max(x2 - x1 - (j.end ? 3 : 0), 2), tone = C['a' + j.agent], gone = j.end && !j.failed ? Math.min(1, (now - j.end) / .5) : 0;
    g.globalAlpha = 1 - .87 * gone * (2 - gone); g.fillStyle = j.failed ? C.fail : tone;
    slab(x1 + (j.end ? 1 : 0), y, w, h - (rows > 1 ? 1 : 0), rows > 1 ? 3 : 7); g.fill();
    const iw = across(j.lang, isz);
    if (h > 20 && w > iw + 14) {
      const ink = gone > .3 ? C['ink-3'] : C['on-a'], left = x1 + 11;
      g.font = font; const label = j.failed ? j.name + ' failed' : j.name, fits = w - iw - 28 >= g.measureText(label).width;
      g.globalAlpha = gone > .3 ? .9 : 1;
      stamp(g, j.lang, left, y + h / 2, isz, ink);
      if (fits || !j.end) {
        g.save(); g.beginPath(); g.rect(x1, y, w - 8, h); g.clip();
        text(label, left + iw + 7, y + h / 2 + .5, font, ink); g.restore();
      }
    }
    g.globalAlpha = 1;
  }
  for (const k of keys) { const x = b.x0 + (now - k.at) * SPEED; g.fillStyle = stuck ? C.fail : C['ink-2']; g.globalAlpha = .85; slab(x, b.top + b.h / 2 - 3, k.w + 2, 6, 3); g.fill(); g.globalAlpha = 1; }
  if ((!wild && !away) || stuck) {
    const label = stuck ? 'your editor is stuttering' : gaming ? 'your game, your editor, your music' : 'kept for you, typing away', f = `600 ${b.s ? 11.5 : 13}px Inter, system-ui, sans-serif`;
    g.font = f; const w = g.measureText(label).width + 20, x = b.s ? W - w - 14 : b.x0 + Math.min(far * .42, 420);
    g.fillStyle = C.scope; slab(x, b.top - 1, w, b.h + 2, 7); g.fill(); text(label, x + 10, b.top + b.h / 2 + .5, f, stuck ? C.fail : C.ink);
  }
  const fade = g.createLinearGradient(W - (b.s ? 40 : 240), 0, W, 0); fade.addColorStop(0, C.scope + '00'); fade.addColorStop(1, C.scope);
  g.fillStyle = fade; g.fillRect(W - (b.s ? 40 : 240), 0, (b.s ? 40 : 240), H);
  g.fillStyle = C.sage; g.fillRect(b.x0 - (b.s ? 7 : 10), b.top, 2.5, b.pitch * CORES - 5);

  agents.forEach((a, i) => {
    const p = crewSpot(b, i), tone = C['a' + i], sub = '400 12.5px Inter, system-ui, sans-serif';
    if (b.s) {
      stamp(g, a.lang, p.x, p.y + 9, 13, tone);
      text(a.what, p.x + across(a.lang, 13) + 5, p.y + 9.5, '600 11.5px Inter, system-ui, sans-serif', C.ink);
    } else {
      stamp(g, a.lang, p.x, p.y + 10, 16, tone);
      text(a.what, p.x + across(a.lang, 16) + 8, p.y + 10.5, '700 14.5px B612, Inter, sans-serif', C.ink);
      text(a.rest ? (a.failed ? `${a.failed} failed, trying again` : `all ${a.total} passed, ${a.mood}`) : a.name, p.x, p.y + 31, sub, a.rest && a.failed ? C.fail : C['ink-2']);
    }
    const step = b.s ? 7 : 8, per = Math.floor(p.w / step), y = p.y + (b.s ? 27 : 45);
    if (!a.rest) for (let n = 0; n < Math.min(a.left.length, per); n++) { g.fillStyle = tone; slab(p.x + n * step, y, step - 2, b.s ? 8 : 9, 2); g.fill(); }
  });
  for (const f of flights) {
    const p = crewSpot(b, f.agent), t = Math.min((now - f.at) / .28, 1), e = 1 - (1 - t) ** 3;
    const sx = p.x + (b.s ? 20 : 90), sy = p.y + (b.s ? 31 : 49), ex = b.x0, ey = b.top + f.core * b.pitch + b.h / 2;
    g.globalAlpha = 1 - t * .3; g.fillStyle = C['a' + f.agent]; slab(sx + (ex - sx) * e - 5, sy + (ey - sy) * e - 6, 20, 12, 5); g.fill(); g.globalAlpha = 1;
  }
}

const say = $('#say');
function speak() {
  const live = running(), waiting = agents.reduce((n, a) => n + a.left.length, 0), used = new Set(live.map(j => j.core)).size;
  let html;
  if (mode === 'wild') {
    if (live.length > CORES) html = `<span class="bad">${live.length} workers fighting over ${CORES} cores.</span> ${crowdFails ? `${crowdFails} ${crowdFails === 1 ? 'test' : 'tests'} failed just from the crowding.` : 'Everyone slows down, you included.'}`;
    else if (used < CORES && waiting) html = `<span class="bad">${CORES - used} cores idle</span> while ${waiting} tests wait. Each suite guessed its own worker count.`;
    else html = `${used} of ${CORES} cores busy, by luck.`;
  } else if (gaming) html = live.length > allowed() ? `Making room for your game. ${live.length} tests slow down, none are stopped.` : `<span class="good">${live.length} cores for tests,</span> ${CORES - allowed()} for your game. ${waiting} tests wait their turn.`;
  else if (live.length > CORES) html = `${live.length} tests were already fighting over the cores. They finish first.`;
  else if (!away && live.some(j => j.core === 0)) html = 'A test is still finishing on your core. After that it’s yours again.';
  else if (away) html = waiting || live.length >= CORES ? `<span class="good">${live.length} of ${CORES} cores working,</span> nobody at the desk, ${waiting} tests lined up.` : `${CORES - live.length} cores free and nothing left to run. Give your agents something to do.`;
  else html = waiting || live.length >= allowed() ? `<span class="good">${live.length} of ${allowed()} cores working,</span> 1 kept for you, ${waiting} tests lined up.` : `${allowed() - live.length} cores free and nothing left to run. Give your agents something to do.`;
  if (say.innerHTML !== html) say.innerHTML = html;
}
const settle = s => { for (let t = 0; t < s; t += 1 / 40) step(1 / 40); };
const refresh = () => { if (still || paused) { if (still) settle(9); draw(); } speak(); };

join(); settle(4); join(); settle(4); join();
colours(); size(); settle(9); draw(); speak();
let last = 0, tick = 0, seen = true;
const frame = t => {
  const dt = Math.min((t - last) / 1000, .05); last = t;
  if (!paused && seen && dt > 0) { step(dt); draw(); if (t - tick > 450) { tick = t; speak(); } }
  requestAnimationFrame(frame);
};
if (!still) requestAnimationFrame(frame);
new IntersectionObserver(e => { seen = e[0].isIntersecting; }).observe(canvas);
new ResizeObserver(() => { size(); draw(); }).observe(canvas.parentElement);
repaint.push(() => { colours(); draw(); });

/* light and dark: follows the system until the visitor picks, and again once the pick matches it */
const lamp = $('#theme');
const name = () => { const to = night() ? 'light' : 'dark'; lamp.dataset.to = to; lamp.setAttribute('aria-label', `Switch to ${to} mode`); lamp.title = `Switch to ${to} mode`; };
function wear(to) {
  const own = to !== (dusk.matches ? 'dark' : 'light'); own ? root.dataset.theme = to : delete root.dataset.theme;
  try { own ? localStorage.setItem('airspace-theme', to) : localStorage.removeItem('airspace-theme'); } catch {}
  name(); repaint.forEach(f => f());
}
lamp.hidden = false; name(); dusk.addEventListener('change', () => { name(); repaint.forEach(f => f()); });
lamp.addEventListener('click', () => {
  const to = lamp.dataset.to; if (still || !document.startViewTransition) return wear(to);
  const b = lamp.getBoundingClientRect(), x = b.left + b.width / 2, y = b.top + b.height / 2, far = Math.hypot(Math.max(x, innerWidth - x), Math.max(y, innerHeight - y));
  document.startViewTransition(() => wear(to)).ready.then(() => root.animate({ clipPath: [`circle(0 at ${x}px ${y}px)`, `circle(${far}px at ${x}px ${y}px)`] }, { duration: 650, easing: 'cubic-bezier(.4,0,.2,1)', pseudoElement: '::view-transition-new(root)' }), () => {});
});
document.fonts?.ready.then(() => draw());

const echo = $('#echo'), press = (list, on) => list.forEach(b => b.setAttribute('aria-pressed', b === on));
$$('[data-mode]').forEach(b => b.addEventListener('click', () => {
  mode = b.dataset.mode; crowdFails = 0; press($$('[data-mode]'), b); $('.site').dataset.run = mode;
  if (mode === 'wild') { gaming = away = false; press($$('[data-desk]'), $('[data-desk=work]')); }
  $$('[data-desk]').forEach(o => { o.disabled = mode === 'wild'; }); $('#desk').style.opacity = mode === 'wild' ? .4 : 1;
  echo.textContent = mode === 'wild' ? CREW[agents.length - 1].cmd : 'aspc gate check'; refresh();
}));
$('#add').addEventListener('click', e => {
  if (agents.length >= CREW.length) { agents.length = 1; jobs = jobs.filter(j => j.agent < 1); flights = []; } else join();
  echo.textContent = mode === 'wild' ? CREW[agents.length - 1].cmd : 'aspc gate check';
  e.target.textContent = agents.length >= CREW.length ? 'Back to one agent' : 'Add an agent'; refresh();
});
$$('[data-desk]').forEach(b => b.addEventListener('click', () => {
  gaming = b.dataset.desk === 'game'; away = b.dataset.desk === 'away'; press($$('[data-desk]'), b);
  echo.textContent = `aspc profile use ${gaming ? 'gaming --for 2h' : away ? 'server' : 'desk'}`; refresh();
}));
$$('[data-pause]').forEach(b => {
  if (still) { b.remove(); return; }
  b.addEventListener('click', () => {
    paused = !paused; $('.site').classList.toggle('paused', paused);
    $$('[data-pause]').forEach(o => { o.setAttribute('aria-label', paused ? 'Play the animation' : 'Pause the animation'); $('svg', o).innerHTML = paused ? '<path d="M6 3.8v12.4a.8.8 0 0 0 1.2.7l9.6-6.2a.8.8 0 0 0 0-1.4L7.2 3.1A.8.8 0 0 0 6 3.8z"/>' : '<rect x="5" y="4" width="3.4" height="12" rx="1"/><rect x="11.6" y="4" width="3.4" height="12" rx="1"/>'; });
  });
});

/* the same three runs, twice: a fixed worker count, then whatever cores are free */
{
const RUNS = [{ what: 'orders-api', lang: 'go', at: 0, work: 128 }, { what: 'storefront', lang: 'ts', at: 12, work: 112 }, { what: 'billing', lang: 'py', at: 28, work: 86 }], WIDE = 80;
$('#starts').innerHTML = RUNS.map((q, i) => `<span style="--x:${q.at / WIDE};--c:var(--a${i})">${glyph(q.lang)}<em>${q.what}<i style="font-style:normal"> starts</i></em></span>`).join('');
// Cores waiting for their next batch, by narrow-screen column, bottom row 0, so the shared strip has honest gaps.
const WAITS = { 3: [2], 5: [5, 6], 8: [1], 10: [4], 11: [4, 7], 14: [0, 3], 16: [6], 18: [2, 5], 20: [1], 21: [1, 4, 6], 22: [0, 1, 6], 23: [0, 1, 3, 6, 7], 24: [0, 1, 3, 4, 6, 7] };
function fill(cap, half) {
  const k = half ? 2 : 1, left = RUNS.map(q => q.work / k), cols = [];
  for (let c = 0; left.some(n => n > 0); c++) {
    const got = RUNS.map(() => 0), waits = cap === CORES ? WAITS[half ? c : c >> 1] ?? [] : [];
    for (let free = CORES - waits.length; free > 0; free--) {
      const next = RUNS.map((q, i) => i).filter(i => RUNS[i].at / k <= c && left[i] > 0 && got[i] < cap).sort((a, b) => got[a] - got[b])[0];
      if (next === undefined) break; got[next]++; left[next]--;
    }
    const ran = got.flatMap((n, i) => Array(n).fill(i));
    cols.push(Array.from({ length: CORES }, (_, y) => waits.includes(y) ? undefined : ran.shift()));
  }
  return { cols, idle: cols.flat().length - cols.flat().filter(run => run !== undefined).length };
}
const SWEEP = 9, HOLD = 8, strips = [['two', 2, 'bad'], ['all', CORES, 'good']].map(([id, cap, tone]) => ({ canvas: $('#' + id), words: $('#say-' + id), cap, tone }));
let clock = still ? SWEEP + 1 : 0, stripsSeen = false, stripW = 0;
function measure() {
  stripW = $('#strips').clientWidth; const half = stripW < 640, d = Math.min(devicePixelRatio || 1, 2);
  for (const s of strips) {
    Object.assign(s, fill(s.cap, half)); s.n = half ? WIDE / 2 : WIDE; s.pitch = stripW / s.n;
    s.canvas.style.height = s.pitch * CORES + 'px'; s.canvas.width = stripW * d; s.canvas.height = s.pitch * CORES * d; s.c = s.canvas.getContext('2d'); s.c.setTransform(d, 0, 0, d, 0, 0);
  }
}
function lay() {
  [...$('#starts').children].forEach((e, i) => e.classList.toggle('on', clock / SWEEP * WIDE >= RUNS[i].at && clock <= SWEEP + HOLD));
  const fade = clock > SWEEP + HOLD ? Math.max(0, 1 - (clock - SWEEP - HOLD) / .6) : 1;
  for (const { c, cols, n, pitch, idle, words, tone } of strips) {
    const at = clock / SWEEP * n, gap = Math.max(1.5, pitch * .16), size = pitch - gap, tall = pitch * CORES, each = SWEEP / n;
    c.clearRect(0, 0, stripW, tall);
    for (let x = 0; x < n; x++) for (let y = 0; y < CORES; y++) {
      const px = x * pitch + gap / 2, py = tall - (y + 1) * pitch + gap / 2, age = (at - x) * each - y * .025, run = cols[x]?.[y];
      if (age <= 0 || x >= cols.length) { c.globalAlpha = 1; c.fillStyle = C.line; c.fillRect(px + size / 2 - 1, py + size / 2 - 1, 2, 2); continue; }
      const t = Math.min(1, age / .34), e = 1 - (1 - t) ** 3; c.globalAlpha = e * fade; c.beginPath();
      if (run === undefined) { c.roundRect(px + .75, py + .75, size - 1.5, size - 1.5, size * .22); c.globalAlpha *= .55; c.strokeStyle = C['ink-3']; c.lineWidth = 1.25; c.stroke(); }
      else { c.roundRect(px, py - (1 - e) * 22, size, size, size * .24); c.fillStyle = C['a' + run]; c.fill(); }
    }
    c.globalAlpha = 1; const done = at >= cols.length, live = cols[Math.floor(at)]?.filter(run => run !== undefined).length ?? 0;
    if (!done) { c.globalAlpha = .7; c.fillStyle = C.sage; c.beginPath(); c.roundRect(at * pitch - 1, 0, 2, tall, 1); c.fill(); c.globalAlpha = 1; }
    const calm = Math.min(1, (at - cols.length) * each - .45);
    if (calm > 0 && n - cols.length > n * .3) {
      c.globalAlpha = calm * fade;
      const x = (cols.length + 1) * pitch, label = 'done, free for the next run'; c.font = `500 ${n < WIDE ? 12 : 14}px Inter, system-ui, sans-serif`; c.textBaseline = 'middle';
      const lines = x + c.measureText(label).width > stripW ? ['done, free for', 'the next run'] : [label];
      const w = Math.max(...lines.map(l => c.measureText(l).width)), h = Math.max(pitch * 1.96, lines.length * 15);
      c.fillStyle = C.ground; c.fillRect(x - 4, tall / 2 - h / 2, w + 8, h); c.fillStyle = C['ink-2']; lines.forEach((l, i) => c.fillText(l, x, tall / 2 + .5 + (i - (lines.length - 1) / 2) * 15)); c.globalAlpha = 1;
    }
    const html = done ? `<span class="${tone}">${idle} squares left empty.</span>` : `<span class="${live < CORES ? 'bad' : 'good'}">${live} of ${CORES} cores working.</span>`;
    if (words.innerHTML !== html) words.innerHTML = html;
  }
}
measure(); lay(); repaint.push(lay); document.fonts?.ready.then(lay);
new ResizeObserver(() => { if ($('#strips').clientWidth !== stripW) { measure(); lay(); } }).observe($('#strips'));
if (!still) {
  let then = 0; const run = t => {
    const dt = Math.min((t - then) / 1000, .05); then = t;
    if (stripsSeen && !paused && dt > 0) { const was = clock; clock += dt; if (clock > SWEEP + HOLD + .8) clock = 0; if (was < SWEEP + .5 || clock > SWEEP + HOLD || clock < was) lay(); }
    requestAnimationFrame(run);
  }; requestAnimationFrame(run);
  new IntersectionObserver(e => { stripsSeen = e[0].isIntersecting; }, { threshold: .3 }).observe($('#strips'));
}
}


/* one project file, and what it turns into */
const PROJECTS = Object.fromEntries($$('.example').map(e => [e.dataset.lang, { name: e.dataset.name, file: e.textContent.trim(), count: [e.dataset.units, e.dataset.apis] }]));
const parts = p => { const [, db, quick, unit, api, gate] = p.file.split('\n\n'); return { db, quick, unit, api, gate }; };
const step1 = p => /^\[steps\.(\w+)\]/.exec(parts(p).quick)[1];
const WHY = Object.fromEntries($$('[data-why]').map(e => [e.dataset.why, e.innerHTML]));
$$('.why.more').forEach(e => e.remove());
const BATCHES = [['quick', 1, 0, .2, [1]], ['unit', 0, 0, .52, [7, 2, 3]], ['unit', 0, 0, .54, [5, 5, 1, 1]], ['unit', 0, 0, .51, [4, 3, 2, 2, 1]], ['unit', 0, 0, .55, [3, 3, 3, 2, 1]], ['unit', 0, 0, .53, [2, 2, 2, 2, 2, 1, 1]], ['unit', 0, 0, .5, [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]], ['api', 2, .24, .4, [4, 3, 2]], ['api', 2, .56, .4, [3, 3, 3]], ['api', 2, .58, .42, [2, 2, 2, 2, 1]]];
const DB = '<svg class="db" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><ellipse cx="12" cy="5.5" rx="7.500" ry="3"/><path d="M4.500 5.500v13c0 1.700 3.400 3 7.500 3s7.500-1.300 7.500-3v-13M4.500 12c0 1.700 3.400 3 7.500 3s7.500-1.300 7.500-3"/></svg>';
const tint = t => t.replace(/&/g, '&amp;').replace(/^(\[.*\])$/gm, '<b>$1</b>').replace(/"[^"]*"|= \d+/g, m => m[0] === '=' ? `= <i>${m.slice(2)}</i>` : `<i>${m}</i>`);
let lang = 'ts', part = 'db', guided = !still, playhead = still ? 1.1 : 0, bars = [], sheetSeen = false;
const tomlOf = () => `${PROJECTS[lang].file}\n`, fileName = $('#file').dataset.name;
const show = k => {
  part = k; $$('[data-part]').forEach(b => b.setAttribute('aria-pressed', b.dataset.part === k)); $('#why').innerHTML = WHY[k]; if (k === 'quick') $('#why code').textContent = step1(PROJECTS[lang]);
  $$('.grp').forEach(e => e.classList.toggle('dim', k !== 'gate' && e.dataset.grp !== (k === 'db' ? 'api' : k))); $$('.db').forEach(e => e.classList.toggle('on', k === 'db' || k === 'api'));
};
$('#langs').innerHTML = Object.keys(PROJECTS).map(k => `<button data-lang="${k}">${glyph(k)}${PROJECTS[k].name}</button>`).join('');
const project = k => {
  lang = k; const p = PROJECTS[k], runs = t => `<span>${t.map(g2 => `<u style="--g:${g2}"></u>`).join('')}</span>`;
  press($$('[data-lang]'), $(`[data-lang=${k}]`));
  $('#file').innerHTML = `<span class="path"><strong>${fileName}</strong>\n\n${tint(p.file.split('\n', 1)[0])}</span>` + Object.entries(parts(p)).map(([id, t]) => `<button data-part="${id}">${tint(t)}</button>`).join('');
  $('#lanes').innerHTML = [['quick', step1(p), 'one command'], ['unit', 'unit', `${p.count[0]} in 6 batches`], ['api', 'api', `${p.count[1]} in 3 batches, a database each`]].map(([id, name, note]) => `<div class="grp" data-grp="${id}"><p><b>${name}</b>${note}</p>${BATCHES.filter(x => x[0] === id).map(([, tone, s2, w2, files]) => `<div class="lane" style="--s:${s2};--w:${w2};--c:var(--a${tone})">${id === 'api' ? DB : ''}<div class="batch">${runs(files)}${runs(files)}</div></div>`).join('')}</div>`).join('');
  bars = $$('.batch', $('#lanes')).map((e, i) => [$('span:last-child', e), BATCHES[i][2], BATCHES[i][3]]); show(part); play(0);
};
function play(dt) {
  playhead += dt / 8.500; if (playhead > 1.42) playhead = 0;
  for (const [e, from, len] of bars) e.style.clipPath = `inset(0 ${(1 - Math.min(1, Math.max(0, (playhead - from) / len))) * 100}% 0 0)`;
  $('#ran').classList.toggle('ok', playhead > 1.01);
}
$('#langs').addEventListener('click', e => { const b = e.target.closest('[data-lang]'); if (b) project(b.dataset.lang); });
for (const type of ['click', 'focusin', 'pointerover']) $('#file').addEventListener(type, e => { const b = e.target.closest('[data-part]'); if (!b || (type === 'pointerover' && e.pointerType === 'touch')) return; guided = false; if (part !== b.dataset.part) show(b.dataset.part); });
project('ts');
if (!still) {
  let then = 0; const run = t => { const dt = Math.min((t - then) / 1000, .05); then = t; if (sheetSeen && !paused && dt > 0) play(dt); requestAnimationFrame(run); }; requestAnimationFrame(run);
  new IntersectionObserver(e => { sheetSeen = e[0].isIntersecting; }, { threshold: .25 }).observe($('.sheet'));
  setInterval(() => { if (guided && sheetSeen && !paused && !document.hidden) { const k = Object.keys(WHY); show(k[(k.indexOf(part) + 1) % k.length]); } }, 4600);
}
async function put(t) {
  try { await navigator.clipboard.writeText(t); return true; } catch {
    const had = document.activeElement, a = document.createElement('textarea'); a.value = t; a.style.cssText = 'position:fixed;opacity:0'; document.body.append(a); a.select(); const ok = document.execCommand('copy'); a.remove(); had?.focus({ preventScroll: true }); return ok;
  }
}
$$('[data-copy]').forEach(b => { const label = $('[aria-live]', b), was = label.textContent; b.addEventListener('click', async () => {
  const kind = b.dataset.copy, cmd = kind === 'install';
  const source = cmd ? $('code', b) : kind === 'file' ? $('#file') : $(`#prompt-${kind} pre`);
  const ok = await put(kind === 'file' ? tomlOf() : source.textContent);
  if (!ok) {
    const shown = source.closest('.prompt') || source; shown.classList.add('show');
    const range = new Range(); range.selectNodeContents(source);
    // The file panel opens with the file's name, which is not part of the file.
    if (kind === 'file') range.setStartAfter($('strong', source));
    getSelection().removeAllRanges(); getSelection().addRange(range);
    const { top, bottom, height } = shown.getBoundingClientRect();
    if (top < 0 || bottom > innerHeight) shown.scrollIntoView({ block: height > innerHeight ? 'start' : 'center' });
  }
  label.textContent = ok ? (cmd || b.dataset.copy === 'file' ? 'Copied' : 'Copied. Paste it to your agent.') : cmd ? 'Select it' : 'Select the text and copy it'; setTimeout(() => { label.textContent = was; }, 2200);
}); });

/* departures board */
const board = $('#board');
const ROWS = $$('.plain', board).map(e => [e.dataset.job, e.dataset.repo, JSON.parse(e.dataset.states)]);
board.setAttribute('role', 'img'); board.setAttribute('aria-label', board.dataset.label);
let turns = ROWS.map(() => 0), tight = null;
const cells = i => {
  const [a, b, states] = ROWS[i], [tone, long, short] = states[turns[i] % states.length];
  return tight ? [...a.padEnd(14).slice(0, 14)].map(c => [c, '']).concat([...short.padEnd(15)].map(c => [c, tone]))
    : [...a.padEnd(14)].map(c => [c, '']).concat([...b.padEnd(11)].map(c => [c, 'q']), [...long.padEnd(31)].map(c => [c, tone]));
};
function layout() {
  const t = board.clientWidth < 640; if (t === tight) return; tight = t;
  board.style.setProperty('--n', cells(0).length);
  board.innerHTML = ROWS.map((_, i) => `<div class="row">${cells(i).map(([c, k]) => `<i class="${k}">${c === ' ' ? '' : c}</i>`).join('')}</div>`).join('');
}
const DRUM = 'abcdefghijklmnopqrstuvwxyz0123456789';
function flap(i) {
  turns[i]++; const row = board.children[i];
  cells(i).forEach(([c, k], n) => {
    const cell = row.children[n], want = c === ' ' ? '' : c;
    if (cell.textContent === want && cell.className.replace(' flip', '') === k) return;
    let spins = 2 + Math.floor(Math.random() * 5); const go = () => { cell.classList.remove('flip'); void cell.offsetWidth; cell.className = k + ' flip'; cell.textContent = spins-- > 0 ? DRUM[Math.floor(Math.random() * DRUM.length)] : want; if (spins >= -1 && cell.textContent !== want) setTimeout(go, 55); };
    setTimeout(go, n * 9);
  });
}
layout(); new ResizeObserver(layout).observe(board);
let boardSeen = false, turn = 0; new IntersectionObserver(e => { boardSeen = e[0].isIntersecting; }).observe(board);
if (!still) setInterval(() => { if (boardSeen && !paused && !document.hidden) flap([0, 4, 1, 3, 2, 5][turn++ % 6]); }, 1900);

/* presets */
const DIAL = Object.fromEntries($$('[data-p]').map(({ dataset: d }) => [d.p, [d.name, +d.cores, d.cpu, d.memory, d.says, d.flags, d.command]]));
const own = { name: '', cores: 5 }, IDEAS = [['Movie night', 5], ['Video call', 4], ['Rendering', 1]];
const cores = $('#cores'), field = $('#name'), slug = n => n.toLowerCase().trim().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '') || 'my-preset';
let chosen = 'desk', demo = !still;
// Set here, so that a reader without scripts is offered no slider that does nothing.
for (const [name, value] of Object.entries({ role: 'slider', tabindex: 0, 'aria-label': cores.dataset.label, 'aria-valuemin': 1, 'aria-valuemax': 8 })) cores.setAttribute(name, value);
// A fixed width cuts off a wide name, so the field grows to the text it holds. In em, because a
// width in pixels goes stale when the font size changes with the window.
const growName = () => { field.style.width = ''; if (field.scrollWidth > field.clientWidth) field.style.width = `${field.scrollWidth / parseFloat(getComputedStyle(field).fontSize) + .1}em`; };
const dial = p => {
  chosen = p;
  const [name, n, cpu, memory, says, tail, command] = p === 'own' ? [slug(own.name), own.cores, own.cores, '"50%"', `<b>${own.cores} of 8 cores for your agents,</b> ${8 - own.cores ? `${8 - own.cores} for you` : 'none held back'}. Drag the bars or type a name.`, '', `aspc profile use ${slug(own.name)}`] : DIAL[p];
  [...cores.children].forEach((c, i) => c.classList.toggle('on', i < n));
  cores.setAttribute('aria-valuenow', n); cores.setAttribute('aria-valuetext', `${n} of 8 cores`);
  $('#dialsay').innerHTML = says; $('#dialcmd').textContent = command + tail;
  $('#toml').innerHTML = `<b>[profiles.${name}]</b>\ncpu = <i>${cpu}</i>\nmemory = <i>${memory}</i>`;
  press($$('[data-p]'), $(`[data-p=${p}]`)); $('#mine').classList.toggle('on', p === 'own'); growName();
};
$$('[data-p]').forEach(b => b.addEventListener('click', () => { demo = false; dial(b.dataset.p); }));
const mine = () => { demo = false; if (chosen !== 'own') dial('own'); };
field.addEventListener('focus', () => { if (demo) { own.name = ''; field.value = ''; growName(); } mine(); });
field.addEventListener('input', () => { own.name = field.value; dial('own'); });
const setCores = n => { demo = false; own.cores = Math.min(8, Math.max(1, n)); dial('own'); };
const drag = e => { const r = cores.getBoundingClientRect(); setCores(Math.ceil((e.clientX - r.left) / r.width * 8)); };
// A finger coming down may be the start of a scroll, so it changes nothing until it has
// lifted as a tap or moved sideways. A mouse cannot scroll this way, and acts at once.
// Browsers choose between scrolling and dragging within about 15px, and thumbs curve, so
// the direction is read once, beyond that.
const SETTLED = 24;
let touch = null;
cores.addEventListener('pointerdown', e => {
  if (e.pointerType === 'mouse') { cores.setPointerCapture(e.pointerId); drag(e); }
  else touch ??= { id: e.pointerId, x: e.clientX, y: e.clientY, sideways: null, was: [chosen, own.cores] };
});
cores.addEventListener('pointermove', e => {
  if (e.pointerType === 'mouse') { if (cores.hasPointerCapture(e.pointerId)) drag(e); return; }
  if (touch?.id !== e.pointerId) return;
  const across = Math.abs(e.clientX - touch.x), along = Math.abs(e.clientY - touch.y);
  if (touch.sideways === null && Math.hypot(across, along) > SETTLED) touch.sideways = across > along;
  if (touch.sideways) drag(e);
});
cores.addEventListener('pointerup', e => {
  if (touch?.id !== e.pointerId) return;
  if (touch.sideways === null) drag(e);
  touch = null;
});
cores.addEventListener('pointercancel', e => {
  if (touch?.id !== e.pointerId) return;
  if (touch.sideways) { own.cores = touch.was[1]; dial(touch.was[0]); }
  touch = null;
});
cores.addEventListener('keydown', e => {
  const by = { ArrowRight: 1, ArrowUp: 1, ArrowLeft: -1, ArrowDown: -1, Home: -8, End: 8 }[e.key]; if (!by) return;
  e.preventDefault(); setCores((chosen === 'own' ? own.cores : DIAL[chosen][1]) + by);
});
dial('desk');
const wait = ms => new Promise(r => setTimeout(r, ms));
async function write() {
  for (let k = 0; demo; k = (k + 1) % IDEAS.length) {
    const [word, n] = IDEAS[k]; own.cores = n;
    for (let i = 1; i <= word.length && demo; i++) { while (paused) await wait(200); if (!demo) break; field.value = own.name = word.slice(0, i); dial('own'); await wait(70 + Math.random() * 60); }
    await wait(3200);
    while (paused || document.hidden) await wait(400);
    for (let i = word.length - 1; i >= 0 && demo; i--) { while (paused) await wait(200); if (!demo) break; field.value = own.name = word.slice(0, i); if (i) dial('own'); await wait(32); }
    if (demo) await wait(260);
    else if (chosen === 'own' && document.activeElement !== field) { field.value = own.name = word; dial('own'); }
    else if (chosen !== 'own') { field.value = own.name = ''; growName(); }
  }
}
if (demo) { const io = new IntersectionObserver(async e => { if (!e[0].isIntersecting) return; io.disconnect(); await wait(1500); if (demo) write(); }, { threshold: .9 }); io.observe($('#words')); }

/* one core */
const one = $('#onecore');
$$('.them', one).forEach(e => e.insertAdjacentHTML('afterbegin', glyph(e.dataset.lang)));
if (!still) one.classList.add('wait');
if (!still) new IntersectionObserver((e, io) => { if (e[0].isIntersecting) { one.classList.remove('wait'); io.disconnect(); } }, { threshold: .6 }).observe(one);

/* asked for against used */
const slots = $('#slots');
const SCENES = JSON.parse(slots.dataset.says).map((says, n) => [...[[0, 'held'], [1, 'held'], [8, '']][n], says]);
const scene = n => { const [full, cls, says] = SCENES[n]; [...slots.children].forEach((c, i) => { c.className = (i < full ? 'full ' : '') + cls; c.style.setProperty('--c', `var(--a${i === 0 ? 0 : 1 + (i % 3)})`); }); $('#slotsay').innerHTML = says; };
let sc = 0; scene(still ? 2 : 0); if (!still) setInterval(() => { if (!paused && !document.hidden) scene(++sc % 3); }, 3400);

