// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-stress %s
// RUN: --jit=off --baseline=off --deopt-stress %s
// RUN: --jit=off --baseline=off --driver=match %s
// RUN: --jit=off --baseline=off --gc-stress %s
// STDOUT-FILE: jit_shape_js_method_leaves.js.out

// Builtin methods the interpreter answers inside the call instruction, on receivers and
// arguments that take the leaf and on ones that must not: every line is node's.
const out = [];
function note(name, f) {
  try {
    out.push(name + "=" + f());
  } catch (err) {
    out.push(name + "!" + (err && err.constructor && err.constructor.name) + ":" + (err && err.message));
  }
}
const N = 2000;

note("push-length", () => {
  const a = [];
  let s = 0;
  for (let i = 0; i < N; i++) s += a.push(i);
  return s + "/" + a.length + "/" + a[N - 1];
});
note("push-kinds", () => {
  const a = [];
  const things = [1, 2.5, "s", null, undefined, { k: 1 }, [1], true, 3n, Symbol.iterator, -0, NaN];
  for (let i = 0; i < N; i++) a.push(things[i % things.length]);
  return a.length + "/" + typeof a[5] + typeof a[9] + Object.is(a[10], -0) + Number.isNaN(a[11]);
});
note("push-many-args", () => {
  const a = [];
  let s = 0;
  for (let i = 0; i < N; i++) s += i & 1 ? a.push(i, i + 1) : a.push();
  return s + "/" + a.length;
});
note("push-frozen", () => {
  const a = Object.freeze([1, 2]);
  let threw = 0;
  for (let i = 0; i < 300; i++) {
    try {
      a.push(i);
    } catch (e) {
      threw += e instanceof TypeError ? 1 : 100;
    }
  }
  return threw + "/" + a.length;
});
note("push-sealed-and-unextensible", () => {
  const a = Object.seal([1]);
  const b = Object.preventExtensions([1]);
  let threw = 0;
  for (let i = 0; i < 200; i++) {
    for (const t of [a, b]) {
      try {
        t.push(i);
      } catch (e) {
        threw++;
      }
    }
  }
  return threw + "/" + a.length + "/" + b.length;
});
note("push-readonly-length", () => {
  const a = [1, 2, 3];
  Object.defineProperty(a, "length", { writable: false });
  let threw = 0;
  for (let i = 0; i < 100; i++) {
    try {
      a.push(i);
    } catch (e) {
      threw++;
    }
  }
  return threw + "/" + a.length;
});
note("push-sparse", () => {
  const a = [];
  a[5] = 1;
  let s = 0;
  for (let i = 0; i < 300; i++) s += a.push(i);
  return s + "/" + a.length + "/" + (0 in a) + (6 in a);
});
note("push-own-props", () => {
  const a = [1];
  a.tag = "t";
  for (let i = 0; i < 300; i++) a.push(i);
  return a.length + a.tag + Object.keys(a).length;
});
note("push-replaced", () => {
  const a = [];
  let calls = 0;
  for (let i = 0; i < 600; i++) {
    if (i === 300) a.push = function (v) { calls++; return Array.prototype.push.call(this, v, v); };
    a.push(i);
  }
  return a.length + "/" + calls;
});
note("push-prototype-patched", () => {
  const original = Array.prototype.push;
  const a = [];
  let calls = 0;
  try {
    for (let i = 0; i < 600; i++) {
      if (i === 200) Array.prototype.push = function (v) { calls++; return original.call(this, v); };
      if (i === 400) Array.prototype.push = original;
      a.push(i);
    }
  } finally {
    Array.prototype.push = original;
  }
  return a.length + "/" + calls;
});
note("push-subclass", () => {
  class Stack extends Array {
    push(v) {
      return super.push(v * 2);
    }
  }
  class Plain extends Array {}
  const s = new Stack();
  const p = new Plain();
  for (let i = 0; i < 500; i++) {
    s.push(i);
    p.push(i);
  }
  return s.length + "/" + s[10] + "/" + p.length + "/" + p[10] + "/" + (p instanceof Plain);
});
note("push-mixed-receivers", () => {
  const targets = [[], { length: 0, push: Array.prototype.push }, [], new (class A extends Array {})()];
  for (let i = 0; i < 800; i++) targets[i % 4].push(i);
  return targets.map((t) => t.length).join(",");
});
note("push-while-iterating", () => {
  const a = [1, 2, 3];
  let n = 0;
  for (const v of a) {
    if (a.length < 50) a.push(v + 1);
    n += v;
  }
  return n + "/" + a.length;
});
note("push-during-sort", () => {
  const a = [5, 3, 9, 1, 7, 2, 8];
  let pushed = 0;
  a.sort((x, y) => {
    if (pushed < 3) {
      a.push(100 + pushed);
      pushed++;
    }
    return x - y;
  });
  return a.length + "/" + pushed;
});

note("pop", () => {
  const a = [];
  let s = 0;
  for (let i = 0; i < N; i++) {
    a.push(i);
    if (i % 3 === 0) s += a.pop();
  }
  while (a.length) s += a.pop();
  return s + "/" + a.pop() + "/" + a.length;
});
note("pop-holes", () => {
  const a = [1, , 3, ,];
  Array.prototype[3] = "inherited";
  let seen;
  try {
    seen = [a.pop(), a.pop(), a.pop(), a.pop(), a.pop()].join("|");
  } finally {
    delete Array.prototype[3];
  }
  return seen + "/" + a.length;
});
note("pop-frozen", () => {
  const a = Object.freeze([1, 2]);
  let threw = 0;
  for (let i = 0; i < 100; i++) {
    try {
      a.pop();
    } catch (e) {
      threw++;
    }
  }
  return threw + "/" + a.length;
});
note("pop-extra-arg", () => {
  const a = [1, 2, 3, 4];
  return [a.pop(1), a.pop(undefined), a.length].join(",");
});
note("shift", () => {
  const a = [];
  let s = 0;
  for (let i = 0; i < 400; i++) {
    a.push(i, i * 2);
    s += a.shift();
  }
  while (a.length > 3) s += a.shift();
  const empty = [];
  return s + "/" + a.join(",") + "/" + empty.shift();
});
note("shift-holes", () => {
  const a = [, 2, , 4];
  const first = a.shift();
  return first + "/" + a.length + "/" + (0 in a) + (1 in a) + "/" + a.shift();
});
note("shift-frozen", () => {
  const a = Object.freeze([1, 2]);
  try {
    a.shift();
    return "no throw";
  } catch (e) {
    return e.constructor.name + a.length;
  }
});

note("includes", () => {
  const a = [1, 2.5, "s", null, undefined, NaN, -0, true, 7n, "long string beyond sixteen units"];
  const o = {};
  a.push(o);
  const needles = [1, 1.0, 2.5, "s", "S", null, undefined, NaN, 0, -0, true, false, 7n, 7, o, {}, "long string beyond " + "sixteen units"];
  let bits = "";
  for (let i = 0; i < N; i++) {
    const hit = a.includes(needles[i % needles.length]);
    if (i < needles.length) bits += hit ? 1 : 0;
  }
  return bits;
});
note("indexOf", () => {
  const a = [1, 2.5, "s", null, undefined, NaN, -0, true, 7n, "s"];
  const needles = [1, 1.0, 2.5, "s", null, undefined, NaN, 0, -0, true, 1n, 7n, 3];
  const at = [];
  for (let i = 0; i < N; i++) {
    const found = a.indexOf(needles[i % needles.length]);
    if (i < needles.length) at.push(found);
  }
  return at.join(",");
});
note("includes-holes", () => {
  const a = [1, , 3];
  let n = 0;
  for (let i = 0; i < 200; i++) n += (a.includes(undefined) ? 1 : 0) + (a.indexOf(undefined) + 1) * 10;
  return n;
});
note("includes-from-index", () => {
  const a = [1, 2, 3, 1];
  return [a.includes(1, 1), a.includes(1, 4), a.indexOf(1, 1), a.indexOf(1, -1), a.includes(3, -2)].join(",");
});
note("includes-frozen", () => {
  const a = Object.freeze([1, 2, 3]);
  let n = 0;
  for (let i = 0; i < 300; i++) n += (a.includes(i & 3) ? 1 : 0) + a.indexOf(2);
  return n;
});

note("charCodeAt", () => {
  const texts = ["ascii text", "caf\u00e9 \u20ac", "a\ud83d\ude00b", "", "\ud800"];
  const indices = [0, 1, 4, 9, 10, -1, 2, 3];
  let s = 0;
  let nans = 0;
  for (let i = 0; i < N; i++) {
    const code = texts[i % texts.length].charCodeAt(indices[i % indices.length]);
    if (Number.isNaN(code)) nans++;
    else s += code;
  }
  return s + "/" + nans;
});
note("charCodeAt-odd-index", () => {
  const t = "abcdef";
  return [t.charCodeAt(), t.charCodeAt(1.9), t.charCodeAt("2"), t.charCodeAt(NaN), t.charCodeAt(null), t.charCodeAt(2 ** 40), t.charCodeAt(-0)].join(",");
});
note("string-search", () => {
  const texts = ["the quick brown fox", "caf\u00e9 \u20ac zone", "a\ud83d\ude00b\ud83d\ude00", ""];
  const needles = ["the", "fox", "", "\u20ac", "\ud83d\ude00", "\ude00", "quick brown", "zone", "x"];
  let s = 0;
  for (let i = 0; i < N; i++) {
    const t = texts[i % texts.length];
    const n = needles[i % needles.length];
    s += t.indexOf(n) + (t.includes(n) ? 100 : 0) + (t.startsWith(n) ? 1000 : 0) + (t.endsWith(n) ? 10000 : 0);
  }
  return s;
});
note("string-search-coerced", () => {
  const t = "a1b2undefinednulltrue";
  return [t.indexOf(1), t.includes(2), t.includes(undefined), t.includes(null), t.startsWith("a", 0), t.endsWith("true"), t.indexOf("b", 3), t.includes(true)].join(",");
});
note("string-search-regexp", () => {
  const t = "abc";
  const seen = [];
  for (const method of ["includes", "startsWith", "endsWith"]) {
    try {
      seen.push(t[method](/b/));
    } catch (e) {
      seen.push(e.constructor.name);
    }
  }
  seen.push(t.indexOf(/b/));
  return seen.join(",");
});
note("string-objects", () => {
  const wrapped = new String("wrapped");
  let s = 0;
  for (let i = 0; i < 300; i++) s += wrapped.charCodeAt(i % 7) + wrapped.indexOf("p") + (wrapped.includes("rap") ? 1 : 0);
  return s;
});
note("string-method-patched", () => {
  const original = String.prototype.charCodeAt;
  let s = 0;
  try {
    for (let i = 0; i < 600; i++) {
      if (i === 200) String.prototype.charCodeAt = function () { return 1; };
      if (i === 400) String.prototype.charCodeAt = original;
      s += "abc".charCodeAt(i % 3);
    }
  } finally {
    String.prototype.charCodeAt = original;
  }
  return s;
});
note("map-int-keys", () => {
  const m = new Map();
  let s = 0;
  for (let i = 0; i < N; i++) {
    s += m.set(i & 255, i) === m ? 1 : 0;
    s += m.get(i & 255) + (m.has((i + 1) & 511) ? 3 : 0) + (m.get(i + 1000) === undefined ? 5 : 0);
  }
  return s + "/" + m.size + "/" + [...m.keys()].slice(0, 5).join(",") + "/" + m.get(255);
});
note("map-key-kinds", () => {
  const o = {};
  const sym = Symbol("s");
  const built = "ke" + String(1 + 1);
  const keys = [0, -0, 0.5, NaN, 1, 1.0, "1", "ke2", built, true, null, undefined, o, {}, sym, 7n, 7, 2 ** 53, 2 ** 31, -(2 ** 31), 1e21, "", " "];
  const m = new Map();
  let s = "";
  for (let round = 0; round < 40; round++) {
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      m.set(k, round * 100 + i);
    }
  }
  for (let i = 0; i < keys.length; i++) s += m.get(keys[i]) + (m.has(keys[i]) ? "y" : "n") + ",";
  return m.size + "/" + s + "/" + m.get("ke" + "2") + m.has(0.0) + m.has(-0) + m.has(NaN) + m.has("1") + m.has(1) + m.has(7n) + m.has({});
});
note("map-computed-string-keys", () => {
  const m = new Map();
  let s = 0;
  for (let i = 0; i < N; i++) {
    const k = "key" + (i % 50);
    if (!m.has(k)) m.set(k, 0);
    m.set(k, m.get(k) + 1);
    s += m.get("key" + (i % 7)) === undefined ? 0 : 1;
  }
  return s + "/" + m.size + "/" + m.get("key49") + "/" + [...m.keys()][3];
});
note("map-growth-and-order", () => {
  const m = new Map();
  for (let i = 0; i < 5000; i++) m.set(i * 7919 % 10007, i);
  let s = 0;
  let last = -1;
  let ordered = true;
  for (const [k, v] of m) {
    s += k ^ v;
    if (v < last) ordered = false;
    last = v;
  }
  return m.size + "/" + s + "/" + ordered;
});
note("map-delete-then-set", () => {
  const m = new Map();
  for (let i = 0; i < 64; i++) m.set(i, i);
  let s = 0;
  for (let i = 0; i < N; i++) {
    const k = i & 63;
    s += m.delete(k) ? 1 : 0;
    s += m.has(k) ? 100 : 0;
    m.set(k, i);
    s += m.get(k) === i ? 2 : 0;
    if (i % 97 === 0) m.set(1000 + i, i);
  }
  return s + "/" + m.size + "/" + [...m.keys()].slice(0, 6).join(",") + "/" + [...m.keys()].slice(-3).join(",");
});
note("map-set-while-iterating", () => {
  const m = new Map([[0, 0]]);
  let n = 0;
  for (const [k] of m) {
    if (k < 300) m.set(k + 1, k);
    if (k % 3 === 0) m.delete(k);
    n += k;
  }
  return n + "/" + m.size;
});
note("map-heap-values", () => {
  const m = new Map();
  const held = [];
  for (let i = 0; i < 3000; i++) {
    const v = { i };
    m.set(i & 127, v);
    if (i % 500 === 0) held.push(m.get(5));
  }
  let s = 0;
  for (const v of m.values()) s += v.i;
  return s + "/" + held.length + "/" + m.get(127).i;
});
note("map-method-patched", () => {
  const original = Map.prototype.get;
  const m = new Map([[1, 10]]);
  let s = 0;
  try {
    for (let i = 0; i < 600; i++) {
      if (i === 200) Map.prototype.get = function (k) { return original.call(this, k) + 1; };
      if (i === 400) Map.prototype.get = original;
      s += m.get(1);
    }
  } finally {
    Map.prototype.get = original;
  }
  return s;
});
note("map-own-method-and-subclass", () => {
  class Counter extends Map {
    get(k) {
      return super.get(k) || 0;
    }
  }
  class Plain extends Map {}
  const c = new Counter();
  const p = new Plain();
  const own = new Map();
  let calls = 0;
  let s = 0;
  for (let i = 0; i < 600; i++) {
    if (i === 300) own.has = function (k) { calls++; return Map.prototype.has.call(this, k); };
    c.set(i & 7, c.get(i & 7) + 1);
    p.set(i & 7, (p.get(i & 7) || 0) + 2);
    own.set(i & 3, i);
    s += own.has(i & 7) ? 1 : 0;
  }
  return c.get(3) + "/" + p.get(3) + "/" + s + "/" + calls + "/" + (p instanceof Plain) + c.get(99);
});
note("map-mixed-receivers", () => {
  const targets = [new Map(), new Set(), new Map(), new WeakMap()];
  const keys = [{}, {}, {}];
  let s = 0;
  for (let i = 0; i < 900; i++) {
    const t = targets[i % 4];
    const k = keys[i % 3];
    if (t instanceof Set) t.add(k);
    else t.set(k, i);
    s += t.has(k) ? 1 : 0;
  }
  return s + "/" + targets[0].size + targets[1].size + targets[2].size;
});
note("map-missing-args", () => {
  const m = new Map();
  let s = "";
  for (let i = 0; i < 300; i++) {
    m.set();
    s = m.get() + "," + m.has() + "," + m.size + "," + m.set(1) .get(1) + "," + m.has(undefined);
  }
  return s;
});
note("set-add", () => {
  const set = new Set();
  let s = 0;
  for (let i = 0; i < N; i++) {
    s += set.add(i & 255) === set ? 1 : 0;
    s += (set.has(i & 511) ? 2 : 0) + (set.has(-i - 1) ? 100 : 0);
  }
  return s + "/" + set.size + "/" + [...set].slice(0, 4).join(",");
});
note("set-key-kinds", () => {
  const o = {};
  const built = "ke" + String(1 + 1);
  const keys = [0, -0, 0.5, NaN, 1, 1.0, "1", "ke2", built, true, null, undefined, o, {}, 7n, 7, 2 ** 53, 1e21, ""];
  const set = new Set();
  for (let round = 0; round < 40; round++) for (let i = 0; i < keys.length; i++) set.add(keys[i]);
  const shown = [...set].map((v) => (typeof v === "object" && v !== null ? "obj" : typeof v === "bigint" ? v + "n" : Object.is(v, -0) ? "-0" : String(v)));
  return set.size + "/" + shown.join("|") + "/" + set.has(0) + set.has(-0) + set.has(NaN) + set.has("ke" + "2") + set.has({});
});
note("set-add-delete-churn", () => {
  const set = new Set();
  let s = 0;
  for (let i = 0; i < 6000; i++) {
    set.add(i % 613);
    if (i % 5 === 0) s += set.delete((i * 31) % 613) ? 1 : 0;
    if (i % 11 === 0) set.add("s" + (i % 17));
  }
  let order = 0;
  let n = 0;
  for (const v of set) order = (order * 31 + (typeof v === "number" ? v : v.length)) % 1000003, n++;
  return s + "/" + set.size + "/" + n + "/" + order;
});
note("set-add-while-iterating", () => {
  const set = new Set([0]);
  let n = 0;
  for (const v of set) {
    if (v < 200) set.add(v + 1);
    if (v % 4 === 0) set.delete(v);
    n += v;
  }
  return n + "/" + set.size;
});
note("set-heap-members", () => {
  const set = new Set();
  const objects = [];
  for (let i = 0; i < 2000; i++) {
    const o = { i };
    if (i % 3 === 0) objects.push(o);
    set.add(o);
    set.add(objects[i % objects.length]);
  }
  let s = 0;
  for (const o of set) s += o.i;
  return set.size + "/" + s + "/" + set.has(objects[5]) + set.has({ i: 0 });
});
note("set-method-patched", () => {
  const original = Set.prototype.add;
  const set = new Set();
  let calls = 0;
  try {
    for (let i = 0; i < 600; i++) {
      if (i === 200) Set.prototype.add = function (v) { calls++; return original.call(this, v * 2); };
      if (i === 400) Set.prototype.add = original;
      set.add(i);
    }
  } finally {
    Set.prototype.add = original;
  }
  return set.size + "/" + calls + "/" + set.has(398) + set.has(399) + set.has(798);
});
note("py-like-append-growth", () => {
  const a = [];
  const b = [];
  for (let i = 0; i < 70000; i++) {
    a.push(i);
    if ((i & 3) === 0) b.push(a.pop() + a.length);
  }
  return a.length + "/" + b.length + "/" + b[b.length - 1] + "/" + a[a.length - 1];
});
console.log(out.join("\n"));
