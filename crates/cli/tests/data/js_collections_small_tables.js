// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// STDOUT-FILE: js_collections_small_tables.out
// Small Map/Set tables: first insertions, the inline limit in both directions, key
// identity, mutation during iteration, spreads and construction from iterables.
const log = [];
const show = (v) => typeof v === "object" && v !== null ? (Array.isArray(v) ? `[${v.map(show)}]` : "{}") :
  Object.is(v, -0) ? "-0" : typeof v === "string" ? JSON.stringify(v) : String(v);
const dump = (c) => `${c.constructor.name}(${c.size}){${[...c].map(show).join(",")}}`;

function keys(round) {
  const o = {}, s = Symbol("s");
  const str = ["a", "b"].join("") + round % 2;           // equal by value, a distinct object each time
  const m = new Map();
  m.set(NaN, "nan").set(0, "zero").set(str, 1).set(1, "one").set("1", "str-one").set(o, "obj").set(s, "sym");
  const out = [m.get(Number("x")), m.get(-0), m.has(-0), m.get("ab" + round % 2), m.get(1.0), m.get("1"),
    m.get({}), m.get(o), m.get(s), m.get(Symbol("s")), m.size];
  m.set(-0, "minus-zero");
  out.push(show([...m.keys()][1]), m.get(0), m.delete(NaN), m.delete(NaN), m.has(NaN), m.size);
  const set = new Set([NaN, 0, -0, NaN, "1", 1, str, "ab" + round % 2, o, o, {}, 1n, 1n, 2n ** 70n, 2n ** 70n]);
  out.push(dump(set), set.has(-0), set.has(1n), set.has(2n ** 70n), set.has(1));
  return out.map(show).join(" ");
}

function limits(n) {
  const m = new Map(), s = new Set();
  const out = [];
  for (let i = 0; i < n; i++) { m.set("k" + i, i); s.add(i * 2); }
  out.push(dump(m), dump(s));
  for (let i = 0; i < n; i += 2) { m.delete("k" + i); s.delete(i * 2); }
  out.push(dump(m), dump(s));
  for (let i = n; i > 0; i--) { m.set("k" + (i - 1), -i); s.add((i - 1) * 2); }
  out.push(dump(m), dump(s));
  for (let i = 0; i < n; i++) { m.delete("k" + i); s.delete(i * 2); }
  m.set("again", 1); s.add("again");
  out.push(dump(m), dump(s));
  m.clear(); s.clear();
  out.push(m.size, s.size, m.get("again"), s.has("again"));
  m.set("after", 2).set("clear", 3); s.add("after").add("clear");
  out.push(dump(m), dump(s));
  return out.join(" ");
}

function mutation(n) {
  const out = [];
  const s = new Set(); for (let i = 0; i < n; i++) s.add(i);
  const kept = s.values();
  const seen = [];
  for (const v of s) {
    seen.push(v);
    if (v === 0) { s.delete(1); s.add("late"); }
    if (v === "late" && s.size < n + 3) s.add("later" + s.size);
    if (v === 2) { s.delete(0); s.add(0); }
  }
  out.push(seen.map(show).join(","), kept.next().value, [...kept].map(show).join(","), kept.next().done);
  const m = new Map(); for (let i = 0; i < n; i++) m.set(i, i * i);
  const order = [];
  m.forEach((value, key, map) => {
    order.push(`${key}=${value}`);
    if (key === 0) { map.delete(n - 1); map.set("x", 1); }
    if (key === "x") { map.clear(); map.set("y", 2); }
  });
  out.push(order.join(","), dump(m));
  const it = m.entries();
  m.delete("y"); m.set("z", 3);
  out.push(show(it.next().value), it.next().done, m.set("w", 4) === m, it.next().done);
  return out.join(" ");
}

class Tally extends Set {
  add(v) { Tally.adds++; return super.add(v * 2); }
}
Tally.adds = 0;
class Pairs extends Map {
  set(k, v) { Pairs.sets++; return super.set(k, [v]); }
}
Pairs.sets = 0;

function construct(round) {
  Tally.adds = 0; Pairs.sets = 0;
  function* gen() { yield 1; yield 2; yield 1; yield round % 3; }
  const holes = [1, , 3]; holes.length = 5;
  const like = { length: 2, 0: "a", 1: "b" };
  const out = [dump(new Set(gen())), dump(new Set(holes)), dump(new Set("hello")), dump(new Set(new Set([3, 4]))),
    dump(new Map(new Map([[1, 2]]))), dump(new Map([[1, 2], [1, 3], [, 4]])), dump(new Set(Array.from(like))),
    show([...new Set(holes)]), show([...new Set()]), show([0, ...new Set([1, 2]), 3, ...new Map([[4, 5]])]),
    show(Array.from(new Set([round % 2, 1, 2]))), show(Array.from(new Map([[1, 2]]).values())),
    dump(new Tally([1, 2, 1])), dump(new Pairs([[1, 2], [3, 4]])), Tally.adds, Pairs.sets];
  for (const bad of [like, 5, null, undefined]) {
    try { out.push(dump(new Set(bad))); } catch (e) { out.push("TypeError:" + (e instanceof TypeError)); }
  }
  const big = new Set(); for (let i = 0; i < 9; i++) big.add(i);
  out.push(show([...big]), Math.max(...new Set([round % 4, 2])));
  return out.join(" ");
}

function patched(round) {
  const SetIteratorPrototype = Object.getPrototypeOf(new Set()[Symbol.iterator]());
  const originalNext = SetIteratorPrototype.next;
  const originalIterator = Set.prototype[Symbol.iterator];
  const s = new Set([1, 2, 3]);
  const out = [show([...s])];
  SetIteratorPrototype.next = function () { const r = originalNext.call(this); if (!r.done) r.value += 10; return r; };
  out.push(show([...s]), dump(new Set(s)), show(Array.from(s)));
  SetIteratorPrototype.next = originalNext;
  Set.prototype[Symbol.iterator] = function* () { yield "patched"; yield round % 2; };
  out.push(show([...s]), dump(new Set(s)));
  Set.prototype[Symbol.iterator] = originalIterator;
  s[Symbol.iterator] = function* () { yield "own"; };
  out.push(show([...s]), dump(new Map([[s, 1]])));
  delete s[Symbol.iterator];
  let n = 0;
  for (const v of s) {
    n += v;
    if (v === 1) SetIteratorPrototype.next = function () { return { done: true, value: undefined }; };
  }
  SetIteratorPrototype.next = originalNext;
  out.push(show([...s]), n);
  return out.join(" ");
}

for (const [name, fn, arg] of [["keys", keys], ["limits", limits, 3], ["limits", limits, 4], ["limits", limits, 5],
  ["limits", limits, 21], ["mutation", mutation, 3], ["mutation", mutation, 4], ["mutation", mutation, 6],
  ["construct", construct], ["patched", patched]]) {
  const seen = new Map();
  for (let round = 0; round < 120; round++) {
    const r = fn(arg ?? round);
    seen.set(r, (seen.get(r) ?? 0) + 1);
  }
  for (const [r, count] of seen) log.push(`${name}${arg ?? ""} x${count}: ${r}`);
}
console.log(log.join("\n"));
