/* How a plane moves: weight on sprung wheels, lift from speed and nose angle, a nose wheel that follows the painted line.
   Lengths are drawing units (a plane is 126 long), times are seconds, angles are radians and nose up is positive. */
const RAD = Math.PI / 180, clamp = (v, a, b) => Math.min(b, Math.max(a, v)), near = (v, to, rate, h) => v + (to - v) * (1 - Math.exp(-rate * h));
const PULL = 113, LEG = 15.4, NOSE = 42, MAIN = -6, SWING = 676, FAR = 184, SAG = 2.7;
const CRUISE = 172, GLIDE = 9 * RAD, TRIM = 11.5 * RAD, VR = 134, TAXI = 46, TURNOFF = 64;

/* Straight, bend, straight, bend, straight. Up to the first bend, distance along it equals x. */
function way(x0, from, to, turn, r1, r2) {
  const side = Math.sign(to - from), sin = Math.sin(turn), cos = Math.cos(turn), rise = r1 * (1 - cos), mid = (Math.abs(to - from) - rise - r2 * (1 - cos)) / sin, a = r1 * turn, b = a + mid, c = b + r2 * turn;
  const flat = d => {
    if (d <= 0) return [d, 0]; if (d < a) return [r1 * Math.sin(d / r1), r1 * (1 - Math.cos(d / r1))];
    if (d < b) return [r1 * sin + (d - a) * cos, rise + (d - a) * sin];
    const q = Math.min(1, (d - b) / (r2 * turn)) * turn; return [r1 * sin + mid * cos + r2 * (sin - Math.sin(turn - q)) + Math.max(0, d - c), rise + mid * sin + r2 * (Math.cos(turn - q) - cos)];
  };
  return { at: s => { const [x, z] = flat(s - x0); return [x0 + x, from + side * z]; }, start: x0, end: x0 + c, reach: z => x0 + a + (Math.abs(z - from) - rise) / sin };
}
const spot = {};
function survey(U) {
  const hold = Math.max(112, U * .11), turn = 60 * RAD, r = 90, lead = r * Math.sin(turn) + (FAR - 66 - r * (1 - Math.cos(turn))) / Math.tan(turn);
  spot.out = way(hold - lead, FAR, 0, turn, r, r); spot.hold = spot.out.reach(66); spot.ready = spot.out.end + 30;
  spot.off = way(U * (U < 1000 ? .74 : .68), 0, FAR, 38 * RAD, 180, 130); spot.aim = U * (U < 1000 ? .16 : .34); spot.push = U < 1000 ? 78 : 60;
}
function plane(kind, s) {
  const inbound = kind === 'in', p = { kind, way: inbound ? spot.off : spot.out, s, v: inbound ? CRUISE : TAXI, vy: 0, y: 0, th: 0, q: 0, lean: 0, sway: 0, spin: 0, spool: inbound ? .02 : .06, pedal: 0, dump: 0, gear: 1, bump: 0, age: 0, phase: inbound ? 'final' : 'taxi' };
  const [nx, nz] = p.way.at(s), [bx, bz] = p.way.at(s - 1), l = Math.hypot(nx - bx, nz - bz); p.mx = nx - (nx - bx) / l * (NOSE - MAIN); p.mz = nz - (nz - bz) / l * (NOSE - MAIN); p.head = Math.atan2(nz - bz, nx - bx);
  if (inbound) { p.y = LEG + (spot.aim - s) * Math.tan(GLIDE); p.vy = -CRUISE * Math.tan(GLIDE); p.th = p.want = TRIM - GLIDE; } else { p.y = LEG - SAG; p.want = 0; }
  p.x = p.mx - MAIN * Math.cos(p.head); p.z = p.mz - MAIN * Math.sin(p.head); p.alt = Math.max(0, p.y - LEG + SAG); return p;
}
/* The pilot: picks a nose angle, a thrust and a brake force for this instant. */
function pilot(p, h) {
  const height = p.y - LEG; p.age += h;
  if (p.phase === 'final') {
    if (!p.flare && height > 25) { const slip = (spot.aim - p.s) * Math.tan(GLIDE) - height; p.want = TRIM - GLIDE + clamp(slip * .012, -.05, .05); p.hold = CRUISE; }
    else { p.flare = true; const sink = -height / 1.2 - 4.5; p.want = clamp(p.want + clamp((sink - p.vy) * .035, -.1, .3) * h, 1 * RAD, 10.5 * RAD); p.hold = 0; }
  } else if (p.phase === 'rollout') {
    p.dump = near(p.dump, 1, 5, h); p.want = Math.max(0, p.want - (p.age > .28 ? 7 : 1) * RAD * h); p.hold = 0;
    const left = Math.max(12, spot.off.start - p.s), need = clamp((p.v * p.v - TURNOFF * TURNOFF) / (2 * left), 0, 118);
    p.pedal += clamp((p.down > .12 || p.age > .9 ? need : 0) - p.pedal, -150 * h, 130 * h);
  } else if (p.phase === 'roll') { p.pedal = 0; p.power = 1; if (p.v > VR) p.want = Math.min(10.5 * RAD, p.want + 13 * RAD * h); }
  else if (p.phase === 'climb') { p.power = 1; p.want = Math.min(17.5 * RAD, p.want + 6 * RAD * h); if (height > 20) p.gear = Math.max(0, p.gear - h * .75); }
  else {
    const stop = p.stop ?? Infinity, bend = Math.abs(p.spin) > .06 ? 40 : TAXI, room = stop - p.s, cap = p.phase === 'off' ? Math.max(54, TURNOFF - p.age * 3) : bend, ease = Math.sqrt(Math.max(0, 40 * room)), go = Math.min(cap, ease);
    if (room < .25 || (p.v < 1.2 && room < 1.5)) { p.v = 0; p.pedal = 0; p.power = 0; p.still = true; } else { p.still = false; const ask = (go - p.v) * 5 - (ease < cap ? 20 : 0); p.power = clamp(ask / 60, 0, .42); p.pedal = near(p.pedal, clamp(-ask, 0, 34), 14, h); }
  }
}
function push(p, h) {
  pilot(p, h);
  const speed = Math.hypot(p.v, p.vy), climb = Math.atan2(p.vy, Math.max(p.v, 1)), air = (speed / CRUISE) ** 2, wind = p.phase === 'final' ? .011 * Math.sin(p.age * 2.3 + p.s * .004) + .007 * Math.sin(p.age * 5.1) : 0;
  const lift = PULL * air * (.34 + 3.3 * clamp(p.th - climb + wind * .6, -.1, .3)) * (1 - .88 * p.dump), drag = air * (8 + 11 * p.gear + 16 * p.dump);
  if (p.hold) p.power = clamp((drag + PULL * Math.sin(climb) + (p.hold - speed) * 1.4) / spot.push, 0, 1); else if (p.phase === 'final' || p.phase === 'rollout') p.power = 0;
  p.lag = near(p.lag ?? p.spool, p.power, 2.6, h); p.spool = near(p.spool, p.lag, 2.6, h); const thrust = p.still ? 0 : p.spool * spot.push;
  const sin = Math.sin(p.th), cos = Math.cos(p.th), rough = Math.min(1, p.v / 90) * (.2 * Math.sin(p.s * .13) + .14 * Math.sin(p.s * .31));
  const leg = (arm, k, c, was) => { const deep = p.gear < 1 ? -9 : rough - (p.y + arm * sin - LEG * cos), rate = (deep - was) / h; return [deep, deep > 0 ? Math.max(0, k * deep + (rate > 0 ? c : c * 1.5) * rate) : 0]; };
  const [md, main] = leg(MAIN, 36, 3.2, p.md ?? SAG), [nd, nose] = leg(NOSE, 6, .6, p.nd ?? SAG - .3); p.md = md; p.nd = nd; p.touch = main > 0; p.down = nose > 0 ? (p.down ?? 0) + h : 0;
  const grip = p.touch ? p.pedal : 0, along = p.still ? 0 : thrust * cos - drag - grip - (p.touch ? 0 : Math.sin(climb) * lift) - (p.touch ? 1.5 : 0);
  p.v = Math.max(0, p.v + along * h); p.vy += (lift * Math.cos(climb) + main + nose + thrust * sin - PULL) * h; p.y += p.vy * h;
  const hands = p.phase === 'final' || p.phase === 'climb' || p.phase === 'roll' ? Math.min(1, air * 1.1) : p.phase === 'rollout' ? Math.max(0, .8 - (p.down ?? 0) * 6) * air : 0;
  p.q += (hands * (24 * (p.want + wind - p.th) - 7.4 * p.q) + (nose * NOSE * cos + main * MAIN * cos - grip * LEG + (p.touch ? thrust * 8.5 : 0)) / SWING - (p.touch ? .8 : 0) * p.q) * h; p.th += p.q * h;
  p.s += p.v * h; const [nx, nz] = p.way.at(p.s), dx = nx - p.mx, dz = nz - p.mz, l = Math.hypot(dx, dz), head = Math.atan2(dz, dx);
  p.mx = nx - dx / l * (NOSE - MAIN); p.mz = nz - dz / l * (NOSE - MAIN); p.spin = (head - p.head) / h; p.head = head; p.x = p.mx - MAIN * Math.cos(head); p.z = p.mz - MAIN * Math.sin(head);
  const tilt = p.touch ? p.v * p.spin * .0026 : p.phase === 'final' && !p.flare ? .03 * Math.sin(p.age * 1.7) : p.phase === 'climb' ? .02 * Math.sin(p.age * 1.3) : 0;
  p.sway += (38 * (tilt - p.lean) - 5.5 * p.sway) * h; p.lean += p.sway * h; p.alt = Math.max(0, p.y - LEG + SAG);
}
