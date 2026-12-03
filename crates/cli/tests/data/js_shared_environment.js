// RUN: %tiers %s
// RUN: --jit-stress %s
// RUN: --gc-stress --jit=off %s
// STDOUT-FILE: js_shared_environment.out
// Closures made by one activation share its environment tuple when every binding they
// capture has one instance per activation; per-iteration bindings keep private tuples.
const out = [];
const log = (...parts) => out.push(parts.join(" "));
const WARM = 40;

// Per-iteration bindings: for (;;) heads and bodies, for-of, for-in, while bodies.
function perIteration(k) {
  const fs = [];
  for (let i = 0; i < 3; i++) {
    const sq = i * i;
    fs.push(() => i + k, () => sq + k, () => i++);
  }
  for (const v of [10, 20]) {
    let w = v + 1;
    fs.push(() => v + k, () => w++);
  }
  for (const key in { a: 1, b: 2 }) fs.push(() => key + k);
  let n = 0;
  while (n < 2) {
    const m = n * 100;
    let t = m;
    fs.push(() => m + k, () => ++t);
    n++;
  }
  do {
    let d = n;
    fs.push(() => d + k + n);
  } while (++n < 4);
  fs[2](); fs[2]();
  return fs.map((f) => f()).join(",");
}

// Closures before and after a const, TDZ, hoisted functions.
function aroundConst(a) {
  const early = () => typeof late === "undefined" ? "?" : late;
  let tdz;
  try { early(); tdz = "no error"; } catch (e) { tdz = e.constructor.name; }
  const peek = () => { try { return hoisted(); } catch (e) { return e.constructor.name; } };
  const before = peek();
  const late = a * 2;
  const after = () => late + a;
  function hoisted() { return late + 1; }
  return [tdz, before, early(), after(), hoisted(), peek()].join(",");
}

// Parameters reassigned, captured in default initialisers, arguments aliasing.
function params(a, b = () => a, c = a + 1) {
  const readA = () => a;
  const readC = () => c;
  a += 10;
  c = c * 2;
  const writeA = (v) => { a = v; };
  const r = [readA(), b(), readC()];
  writeA(99);
  r.push(readA(), b(), arguments.length);
  return r.join(",");
}

// Three levels: the middle function passes the outer bindings through.
function outer(x, y) {
  const z = x + y;
  let count = 0;
  const mid = (m) => {
    const inner = (i) => {
      const leaf = () => x + y + z + m + i + count;
      const bump = () => ++count;
      return [leaf, bump];
    };
    const other = () => z * m + count;
    return [inner, other];
  };
  const tick = () => ++count;
  return [mid, tick, () => count];
}

// Siblings observe each other's writes; each activation has its own bindings.
function counter(start) {
  let value = start;
  const step = 2;
  return {
    inc: () => (value += step),
    dec: () => (value -= step),
    get: () => value,
    reset: () => { value = start; },
  };
}

// Recursion and re-entrant activations.
function tree(depth, tag) {
  const here = tag + depth;
  const name = () => here;
  const kids = depth > 0 ? [tree(depth - 1, tag + "l"), tree(depth - 1, tag + "r")] : [];
  const all = () => [name(), ...kids.flatMap((kid) => kid())];
  return all;
}

// Generators and async functions suspended between creation sites.
function* gen(a) {
  const first = () => a + 1;
  const got = yield first;
  const second = () => a + got;
  let local = got * 2;
  yield second;
  const third = () => (local += a);
  yield third;
  return () => [first(), second(), third()].join("/");
}
async function asyncSites(a) {
  const before = () => a;
  const b = await Promise.resolve(a + 1);
  const mid = () => a + b;
  let c = await mid();
  const after = () => (c += b);
  await null;
  return [before(), mid(), after(), after()].join(",");
}

// try/catch/finally bindings.
function guarded(v) {
  const fs = [];
  try {
    const t = v + 1;
    fs.push(() => t);
    throw new Error("e" + v);
  } catch (err) {
    const c = err.message;
    fs.push(() => c + v, () => err.message.length);
  } finally {
    const f = v * 3;
    fs.push(() => f, () => fs.length + v);
  }
  return fs.map((g) => g()).join(",");
}

// Classes and methods made in functions; private names; named function expressions.
function makeClass(seed, label) {
  const scale = seed * 2;
  class Box {
    #v;
    static made = 0;
    constructor(v) { this.#v = v; Box.made++; }
    get value() { return this.#v * scale; }
    describe() { return label + ":" + this.value + ":" + seed; }
    static count() { return Box.made + seed; }
    bump = () => ++this.#v + scale;
  }
  const fact = function self(n) { return n <= 1 ? 1 : n * self(n - 1) + (seed - seed); };
  const obj = { tag() { return label + scale; }, get twice() { return scale * 2; } };
  return [Box, fact, obj];
}

// Direct eval keeps every binding reachable by name.
function dynamic(a) {
  const hidden = a + 5;
  const f = () => eval("hidden + a");
  const g = (name) => eval(name);
  return [f(), g("hidden"), g("a")].join(",");
}

// Closures in a loop over bindings declared outside it share one environment.
function sameBinding(k) {
  let total = 0;
  const add = [];
  for (let i = 0; i < 3; i++) add.push((v) => (total += v + k));
  add.forEach((f, i) => f(i));
  return total;
}

// Switch, labels and conditional creation sites.
function branches(sel, p) {
  const base = p + 1;
  let made;
  switch (sel) {
    case 0: { const a = () => base; made = a; break; }
    case 1: { let q = p; const b = () => ++q + base; made = b; break; }
    default: made = () => p - base;
  }
  const tail = sel === 1 ? () => base * 2 : () => p * 2;
  return made() + "," + tail();
}

// More captures than fit any small window.
function wide(s) {
  const v0 = s, v1 = s + 1, v2 = s + 2, v3 = s + 3, v4 = s + 4, v5 = s + 5, v6 = s + 6, v7 = s + 7;
  const v8 = s + 8, v9 = s + 9, v10 = s + 10, v11 = s + 11, v12 = s + 12, v13 = s + 13;
  let m0 = 0, m1 = 1, m2 = 2, m3 = 3, m4 = 4, m5 = 5, m6 = 6, m7 = 7, m8 = 8, m9 = 9;
  let n = 0;
  const many = [];
  let w0 = s + 0, w1 = s + 1, w2 = s + 2, w3 = s + 3, w4 = s + 4, w5 = s + 5, w6 = s + 6, w7 = s + 7, w8 = s + 8, w9 = s + 9, w10 = s + 10, w11 = s + 11, w12 = s + 12, w13 = s + 13, w14 = s + 14, w15 = s + 15, w16 = s + 16, w17 = s + 17, w18 = s + 18, w19 = s + 19, w20 = s + 20, w21 = s + 21, w22 = s + 22, w23 = s + 23, w24 = s + 24, w25 = s + 25, w26 = s + 26, w27 = s + 27, w28 = s + 28, w29 = s + 29, w30 = s + 30, w31 = s + 31, w32 = s + 32, w33 = s + 33, w34 = s + 34, w35 = s + 35, w36 = s + 36, w37 = s + 37, w38 = s + 38, w39 = s + 39, w40 = s + 40, w41 = s + 41, w42 = s + 42, w43 = s + 43, w44 = s + 44, w45 = s + 45, w46 = s + 46, w47 = s + 47, w48 = s + 48, w49 = s + 49, w50 = s + 50, w51 = s + 51, w52 = s + 52, w53 = s + 53, w54 = s + 54, w55 = s + 55, w56 = s + 56, w57 = s + 57, w58 = s + 58, w59 = s + 59, w60 = s + 60, w61 = s + 61, w62 = s + 62, w63 = s + 63, w64 = s + 64, w65 = s + 65, w66 = s + 66, w67 = s + 67, w68 = s + 68, w69 = s + 69;
  many.push(() => w0++ + m0 + v0);
  many.push(() => w1++ + m1 + v1);
  many.push(() => w2++ + m2 + v2);
  many.push(() => w3++ + m3 + v3);
  many.push(() => w4++ + m4 + v4);
  many.push(() => w5++ + m5 + v5);
  many.push(() => w6++ + m6 + v6);
  many.push(() => w7++ + m7 + v7);
  many.push(() => w8++ + m8 + v8);
  many.push(() => w9++ + m9 + v9);
  many.push(() => w10++ + m0 + v10);
  many.push(() => w11++ + m1 + v11);
  many.push(() => w12++ + m2 + v12);
  many.push(() => w13++ + m3 + v13);
  many.push(() => w14++ + m4 + v0);
  many.push(() => w15++ + m5 + v1);
  many.push(() => w16++ + m6 + v2);
  many.push(() => w17++ + m7 + v3);
  many.push(() => w18++ + m8 + v4);
  many.push(() => w19++ + m9 + v5);
  many.push(() => w20++ + m0 + v6);
  many.push(() => w21++ + m1 + v7);
  many.push(() => w22++ + m2 + v8);
  many.push(() => w23++ + m3 + v9);
  many.push(() => w24++ + m4 + v10);
  many.push(() => w25++ + m5 + v11);
  many.push(() => w26++ + m6 + v12);
  many.push(() => w27++ + m7 + v13);
  many.push(() => w28++ + m8 + v0);
  many.push(() => w29++ + m9 + v1);
  many.push(() => w30++ + m0 + v2);
  many.push(() => w31++ + m1 + v3);
  many.push(() => w32++ + m2 + v4);
  many.push(() => w33++ + m3 + v5);
  many.push(() => w34++ + m4 + v6);
  many.push(() => w35++ + m5 + v7);
  many.push(() => w36++ + m6 + v8);
  many.push(() => w37++ + m7 + v9);
  many.push(() => w38++ + m8 + v10);
  many.push(() => w39++ + m9 + v11);
  many.push(() => w40++ + m0 + v12);
  many.push(() => w41++ + m1 + v13);
  many.push(() => w42++ + m2 + v0);
  many.push(() => w43++ + m3 + v1);
  many.push(() => w44++ + m4 + v2);
  many.push(() => w45++ + m5 + v3);
  many.push(() => w46++ + m6 + v4);
  many.push(() => w47++ + m7 + v5);
  many.push(() => w48++ + m8 + v6);
  many.push(() => w49++ + m9 + v7);
  many.push(() => w50++ + m0 + v8);
  many.push(() => w51++ + m1 + v9);
  many.push(() => w52++ + m2 + v10);
  many.push(() => w53++ + m3 + v11);
  many.push(() => w54++ + m4 + v12);
  many.push(() => w55++ + m5 + v13);
  many.push(() => w56++ + m6 + v0);
  many.push(() => w57++ + m7 + v1);
  many.push(() => w58++ + m8 + v2);
  many.push(() => w59++ + m9 + v3);
  many.push(() => w60++ + m0 + v4);
  many.push(() => w61++ + m1 + v5);
  many.push(() => w62++ + m2 + v6);
  many.push(() => w63++ + m3 + v7);
  many.push(() => w64++ + m4 + v8);
  many.push(() => w65++ + m5 + v9);
  many.push(() => w66++ + m6 + v10);
  many.push(() => w67++ + m7 + v11);
  many.push(() => w68++ + m8 + v12);
  many.push(() => w69++ + m9 + v13);
  const sum = () => v0 + v1 + v2 + v3 + v4 + v5 + v6 + v7 + v8 + v9 + v10 + v11 + v12 + v13;
  const mut = () => (m0 += 1, m1 += m0, m2 += m1, m3 + m4 + m5 + m6 + m7 + m8 + m9 + m2);
  const all = () => w0 + w1 + w2 + w3 + w4 + w5 + w6 + w7 + w8 + w9 + w10 + w11 + w12 + w13 + w14 + w15 + w16 + w17 + w18 + w19 + w20 + w21 + w22 + w23 + w24 + w25 + w26 + w27 + w28 + w29 + w30 + w31 + w32 + w33 + w34 + w35 + w36 + w37 + w38 + w39 + w40 + w41 + w42 + w43 + w44 + w45 + w46 + w47 + w48 + w49 + w50 + w51 + w52 + w53 + w54 + w55 + w56 + w57 + w58 + w59 + w60 + w61 + w62 + w63 + w64 + w65 + w66 + w67 + w68 + w69;
  let acc = 0;
  for (const f of many) acc += f();
  return [sum(), mut(), mut(), acc, all(), n].join(",");
}

function run(round) {
  const r = [];
  r.push(perIteration(round));
  r.push(aroundConst(round));
  r.push(params(round));
  r.push(params(round, () => "b"));
  const [mid, tick, read] = outer(round, 2);
  const [inner, other] = mid(3);
  const [leaf, bump] = inner(4);
  tick(); bump();
  r.push([leaf(), other(), read()].join(","));
  const c1 = counter(round), c2 = counter(100);
  c1.inc(); c1.inc(); c2.dec(); c1.dec();
  r.push([c1.get(), c2.get()].join(","));
  c1.reset();
  r.push(c1.get());
  r.push(tree(2, "t" + round)().join(""));
  const g = gen(round);
  const first = g.next().value;
  const second = g.next(5).value;
  const third = g.next().value;
  r.push([first(), second(), third(), third(), g.next().value()].join(","));
  r.push(guarded(round));
  const [Box, fact, obj] = makeClass(round, "L");
  const box = new Box(3);
  r.push([box.value, box.describe(), Box.count(), box.bump(), fact(5), obj.tag(), obj.twice].join(","));
  r.push(dynamic(round));
  r.push(sameBinding(round));
  r.push([branches(0, round), branches(1, round), branches(2, round)].join(";"));
  r.push(wide(round));
  return r.join(" | ");
}

let last;
for (let round = 0; round < WARM; round++) {
  const text = run(round);
  if (round < 2 || round === WARM - 1) log(round, text);
  last = text;
}
const settled = [];
for (let round = 0; round < 6; round++) settled.push(asyncSites(round));
Promise.all(settled).then((values) => {
  log("async", values.join(" ; "));
  console.log(out.join("\n"));
});
