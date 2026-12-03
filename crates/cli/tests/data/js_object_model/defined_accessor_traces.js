// RUN: %s
// RUN: --jit=on %s ir
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: defined_accessor_traces.out
"use strict";
// Hot reads of objects that share their layout's descriptors: accessors written in a
// literal or defined by Object.defineProperty, with a getter, a getter and setter, and the
// data properties beside them, their values inline or in a buffer. With the argument `ir`
// each read loop's trace must hold the read itself (no call of any kind); in every mode the
// values must be node's, also when a store or a redefinition comes between two reads.
const jit = process.argv.includes("ir") ? require("x2:jit") : null;
if (jit) jit.retain("ir");
const lines = [];

function total() { return this.base + this.extra; }
function scaled() { return this.base * 3; }
function setBase(value) { this.base = value; }

// The first literal of a site that gains a key has no spare word (a buffer); the later
// ones have. A literal of nine keys never has.
function defined(i) {
  const object = { base: i, extra: i & 7 };
  Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
  return object;
}
function definedPair(i) {
  const object = { base: i, extra: i & 7 };
  Object.defineProperty(object, "total", { get: total, set: setBase, enumerable: true, configurable: true });
  return object;
}
function wide(i) {
  const object = { k0: 0, k1: 1, k2: 2, base: i, k3: 3, k4: 4, k5: 5, extra: i & 7, k6: 6 };
  Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
  return object;
}
function widePair(i) {
  const object = { k0: 0, k1: 1, k2: 2, base: i, k3: 3, k4: 4, k5: 5, extra: i & 7, k6: 6 };
  Object.defineProperty(object, "total", { get: total, set: setBase });
  return object;
}
function converted(i) {
  const object = { base: i, total: null, extra: i & 7 };
  Object.defineProperty(object, "total", { get: total });
  return object;
}
function literal(i) {
  return { base: i, extra: i & 7, get total() { return this.base + this.extra; } };
}
function literalPair(i) {
  return { base: i, extra: i & 7, get total() { return this.base + this.extra; }, set total(value) { this.base = value; } };
}
function typed(i) {
  const object = { base: i, extra: i & 7, text: "t" + (i & 3), ratio: i + 0.5, child: { depth: i }, list: [i, i + 1], flag: true, none: undefined, nothing: null };
  Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
  return object;
}

const sites = { defined, definedPair, wide, widePair, converted, literal, literalPair };
const made = {};
// Every site's first object comes first: the mixed population is the usual one.
for (const [name, make] of Object.entries(sites)) {
  made[name] = [];
  for (let i = 0; i < 16; i++) made[name].push(make(i));
}

// One function per loop, so each has a trace of its own.
function readers() {
  return {
    getter(objects, n) {
      let sum = 0;
      for (let i = 0; i < n; i++) sum += objects[i & 15].total;
      return sum;
    },
    data(objects, n) {
      let sum = 0;
      for (let i = 0; i < n; i++) sum += objects[i & 15].extra;
      return sum;
    },
  };
}
const N = 20000;
const inlined = (fn, label) => {
  if (!jit) return;
  const trace = jit.tracesOf(fn).find(t => t.kind === "loop" && !t.retired);
  if (trace === undefined) throw new Error(`${label}: no loop trace`);
  const calls = trace.ir().split("\n").filter(line => /\bCALL\w*\b/.test(line));
  if (calls.length !== 0) throw new Error(`${label}: the trace calls out\n${calls.join("\n")}`);
};
for (const [name, objects] of Object.entries(made)) {
  const read = readers();
  lines.push(`${name}: getter ${read.getter(objects, N)} data ${read.data(objects, N)}`);
  inlined(read.getter, `${name} getter`);
  inlined(read.data, `${name} data`);
}

// Data properties of every kind beside an accessor.
{
  const objects = [];
  for (let i = 0; i < 16; i++) objects.push(typed(i));
  const kinds = {
    text(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].text.length; return sum; },
    ratio(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].ratio; return sum; },
    child(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].child.depth; return sum; },
    list(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].list.length; return sum; },
    flag(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].flag ? 2 : 1; return sum; },
    none(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].none === undefined ? 2 : 1; return sum; },
    nothing(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].nothing === null ? 2 : 1; return sum; },
    missing(n) { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].absent === undefined ? 2 : 1; return sum; },
  };
  for (const [name, read] of Object.entries(kinds)) {
    lines.push(`typed ${name}: ${read(N)}`);
    if (name !== "missing") inlined(read, `typed ${name}`);
  }
  // The same sites after the values change kind on some objects.
  objects[3].ratio = 7;
  objects[5].flag = false;
  objects[6].none = 0;
  objects[7].text = [1, 2, 3];
  objects[8].child = { depth: 0.25 };
  objects[9].nothing = undefined;
  objects[10].list = "ab";
  lines.push("typed changed: " + Object.values(kinds).map(read => read(2000)).join(" "));
}

// A store, a setter call or a redefinition between two reads of one object in one iteration.
for (const name of ["defined", "definedPair", "wide", "widePair", "literalPair", "literal"]) {
  const objects = [];
  for (let i = 0; i < 16; i++) objects.push(sites[name](i));
  const between = (n) => {
    let sum = 0;
    for (let i = 0; i < n; i++) {
      const object = objects[i & 15];
      const before = object.total;
      object.base = i & 31;
      const stored = object.total;
      object.extra = before & 3;
      sum += before + stored * 2 + object.total * 3 + object.base + object.extra;
    }
    return sum;
  };
  const setter = (n) => {
    let sum = 0;
    for (let i = 0; i < n; i++) {
      const object = objects[i & 15];
      const before = object.total;
      try { object.total = i & 15; } catch (error) { sum += 1; }
      sum += before + object.total + object.base;
    }
    return sum;
  };
  const redefine = (n) => {
    let sum = 0;
    for (let i = 0; i < n; i++) {
      const object = objects[i & 15];
      sum += object.total ?? 9;
      try {
        if ((i & 1023) === 1000) Object.defineProperty(object, "total", { get: scaled, configurable: true });
        if ((i & 1023) === 1001) Object.defineProperty(object, "extra", { get: scaled, configurable: true });
        if ((i & 2047) === 1002) object.fresh = i;
        if ((i & 4095) === 3003) delete object.total;
      } catch (error) {
        sum += 7;
      }
      sum += (object.total ?? 5) + (object.extra ?? 3);
    }
    return sum;
  };
  lines.push(`${name}: between ${between(N)} setter ${setter(N)} redefine ${redefine(N)} keys ${objects.map(object => Object.keys(object).length).join("")}`);
}

// Getters of two functions and of none at one site; an own getter over an inherited one.
{
  const objects = [];
  for (let i = 0; i < 16; i++) {
    const object = { base: i, extra: 1 };
    Object.defineProperty(object, "total", { get: i % 5 === 4 ? scaled : i === 7 ? undefined : total, enumerable: true, configurable: true });
    objects.push(i % 4 === 3 ? Object.create(object) : object);
  }
  const read = (n) => { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].total ?? 100; return sum; };
  lines.push(`mixed getters: ${read(N)}`);
}

// One read site, receivers of three layouts: two build sites and an object with a table of
// its own. Each layout the loop trace did not record takes a side trace that starts at the
// read; neither may give up there.
{
  const reordered = (i) => {
    const object = { extra: i & 7, base: i, more: 1 };
    Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
    return object;
  };
  const objects = [];
  for (let i = 0; i < 16; i++) objects.push((i & 1 ? defined : reordered)(i));
  objects[5].fresh = 1;
  const read = (n) => { let sum = 0; for (let i = 0; i < n; i++) sum += objects[i & 15].total; return sum; };
  if (jit) jit.events();
  lines.push(`several layouts: ${read(N)} ${read(N)}`);
  if (jit) {
    const aborts = jit.events().filter(event => event.kind === "abort");
    if (aborts.length !== 0) throw new Error(`several layouts: ${aborts.length} recordings aborted: ${aborts[0].reason}`);
  }
}

// Reads of absent, data and accessor names of mixed objects after a getter ran in the same
// frame: a read that finds no getter must not run the one the last read left prepared.
{
  const num = value => typeof value === "number" && value === value ? value : typeof value === "string" ? value.length : 3;
  const objects = [];
  for (let i = 0; i < 24; i++) {
    const object = [defined, definedPair, literal, literalPair, wide][i % 5](i);
    if (i % 7 === 3) Object.defineProperties(object, { k0: { get: scaled, enumerable: true, configurable: true }, k1: { get: total, set: setBase, configurable: true } });
    if (i % 11 === 5) object.k0 = "plain";
    objects.push(object);
  }
  let sum = 0;
  for (let round = 0; round < 400; round++) {
    for (const object of objects) {
      let first, second;
      try { first = object.total; second = object.missing; } catch (error) { first = "E"; }
      sum += num(first) + num(second) + num(object.base) + num(object.extra) + num(object.k0) + num(object.k1) + num(object.absent);
    }
  }
  lines.push(`after a getter: ${sum}`);
}

console.log(lines.join("\n"));
