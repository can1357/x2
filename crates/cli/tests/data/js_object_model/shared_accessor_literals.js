// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: shared_accessor_literals.out
"use strict";
// Object literals with accessors made at one site share everything but their values. Each
// change of one object (redefinition, deletion, new keys, freezing, a new prototype) must
// leave its siblings, and the objects the site makes afterwards, as they were.
const lines = [];
const attempt = (...actions) => actions.map(action => { try { action(); return "ok"; } catch (error) { return error.constructor.name; } }).join("/");
const note = (label, value) => lines.push(`${label}: ${value}`);
const describe = object => Reflect.ownKeys(object).map(key => {
  const d = Object.getOwnPropertyDescriptor(object, key);
  const flags = (d.enumerable ? "e" : "-") + (d.configurable ? "c" : "-") + ("writable" in d ? (d.writable ? "w" : "-") : "a");
  const body = "value" in d
    ? (typeof d.value === "function" ? `fn ${d.value.name}` : JSON.stringify(d.value))
    : `${d.get ? d.get.name : d.get}/${d.set ? d.set.name : d.set}`;
  return `${String(key)}[${flags}]=${body}`;
}).join(" ");

function make(i) {
  let hidden = i;
  return {
    id: i,
    get plain() { return hidden; },
    fn() { return this.id; },
    get both() { return hidden * 2; },
    set both(value) { hidden = value / 2; },
    arrow: () => i,
    set only(value) { hidden = -value; },
    get viaThis() { return this.id + 100; },
    list: [i, i + 1],
    pair: null,
  };
}
const state = object => {
  const read = key => { try { const v = object[key]; return typeof v === "function" ? "fn" : JSON.stringify(v); } catch (error) { return error.constructor.name; } };
  return ["id", "plain", "both", "only", "viaThis", "list", "pair", "extra"].map(key => `${key}=${read(key)}`).join(" ");
};

// Descriptor round trips and every enumeration, hot.
let round = "";
for (let i = 0; i < 300; i++) {
  const object = make(i);
  const descriptors = Object.getOwnPropertyDescriptors(object);
  const copy = Object.defineProperties({}, descriptors);
  copy.both = 40;
  const text = [describe(object), describe(copy), Object.keys(object).join(), JSON.stringify(Object.entries(object).map(([k, v]) => [k, typeof v])),
    JSON.stringify(object), JSON.stringify(Object.values(object).map(v => typeof v)), object.plain, copy.plain, copy.both,
    "plain" in object, Object.hasOwn(object, "only"), object.propertyIsEnumerable("both"), Object.isFrozen(object), Object.isSealed(object), Object.isExtensible(object)].join(" | ");
  if (i === 299) round = text;
}
note("round trip", round);
const forIn = []; for (const key in make(1)) forIn.push(key);
note("for-in", forIn.join());
note("spread", `${describe({ ...make(2) })} || ${describe(Object.assign({}, make(3)))} || ${describe(Object.assign(make(4), { both: 10, extra: 1 }))}`);
note("spread into accessors", describe({ ...make(5), get plain() { return "late"; }, id: "over" }));
note("structuredClone", typeof structuredClone === "function" ? describe(structuredClone({ a: 1, get g() { return [1, 2]; }, set s(v) {}, get both() { return "b"; }, set both(v) {} })) : "none");
note("reflect", [Reflect.get(make(6), "viaThis", { id: 1 }), Reflect.set(make(6), "both", 8), Reflect.set(make(6), "plain", 8), Reflect.has(make(6), "only"),
  Reflect.getOwnPropertyDescriptor(make(6), "only").set.name, Reflect.defineProperty(make(6), "plain", { value: 1 }), Reflect.deleteProperty(make(6), "both")].join());

// One object changes; its siblings and later objects do not.
const siblings = () => `${describe(before)} ## ${describe(make(9))}`;
const before = make(8);
const pristine = siblings();
const check = (label, object) => note(label, `${describe(object)} :: ${state(object)}${siblings() === pristine ? "" : " SIBLINGS CHANGED " + siblings()}`);

let o = make(10);
Object.defineProperty(o, "plain", { value: "data", writable: true, enumerable: true, configurable: true });
check("getter->data", o);
Object.defineProperty(o, "plain", { get() { return "again"; }, enumerable: true, configurable: true });
check("data->getter", o);
Object.defineProperty(o, "both", { set: undefined });
check("setter removed", o);
Object.defineProperty(o, "id", { get() { return 77; }, configurable: true });
check("data key->getter", o);

o = make(11);
Object.defineProperty(o, "both", { enumerable: false });
check("attributes only", o);
o = make(12);
Object.defineProperty(o, "only", { get() { return "now readable"; } });
check("getter added to setter", o);
o = make(13);
delete o.plain;
check("delete getter", o);
delete o.id;
o.plain = "plain data";
o.id = "back";
check("delete data, re-add", o);
o = make(14);
o.extra = "new key";
check("new key", o);
o.both = 50;
o.only = 7;
check("setters after new key", o);
o = make(15);
o.both = 30;
check("setter on shared", o);
note("writes to getters", attempt(() => { o.plain = "ignored"; }, () => { o.viaThis = "ignored"; }));
check("after refused writes", o);
note("strict write to getter", (() => { "use strict"; try { make(16).plain = 1; return "stored"; } catch (error) { return error.constructor.name; } })());
note("setter-only read", `${make(17).only} ${JSON.stringify(Object.getOwnPropertyDescriptor(make(17), "only"), (k, v) => typeof v === "function" ? v.name : v)}`);

o = Object.freeze(make(18));
note("frozen writes", attempt(() => { o.both = 99; }, () => { o.id = 5; }, () => { delete o.plain; }, () => { o.extra = 1; }));
check("frozen", o);
note("frozen flags", `${Object.isFrozen(o)} ${Object.isSealed(o)} ${Object.isExtensible(o)}`);
o = Object.seal(make(19));
note("sealed writes", attempt(() => { o.id = "sealed write"; }, () => { o.both = 4; }, () => { delete o.only; }, () => { o.extra = 1; }));
check("sealed", o);
o = Object.preventExtensions(make(20));
note("not extensible writes", attempt(() => { o.extra = 1; }, () => { delete o.viaThis; }));
check("not extensible", o);
note("fresh flags", `${Object.isFrozen(make(21))} ${Object.isSealed(make(21))} ${Object.isExtensible(make(21))}`);

o = make(22);
Object.setPrototypeOf(o, { extra: "inherited", get plain() { return "shadowed"; } });
check("prototype set", o);
Object.setPrototypeOf(o, null);
check("null prototype", o);
const child = Object.create(make(23));
child.both = 12;
child.only = 3;
note("inherited", `${state(child)} own=${Object.keys(child)} ${child.fn()} ${Object.getPrototypeOf(child).both}`);
child.id = "child";
note("inherited this", `${child.viaThis} ${Object.getPrototypeOf(child).viaThis}`);

// Getters that change their own object.
function selfish(i) {
  return {
    n: i,
    get once() { delete this.once; return "first"; },
    get redefine() { Object.defineProperty(this, "redefine", { value: this.n, configurable: true, enumerable: true }); return "getter"; },
    get grow() { this["k" + this.n] = true; return Object.keys(this).length; },
  };
}
let selfLog = "";
for (let i = 0; i < 120; i++) {
  const s = selfish(i);
  const text = [s.once, s.once, s.redefine, s.redefine, s.grow, s.grow, describe(s)].join(" ");
  if (i === 119) selfLog = text;
}
note("self-modifying", selfLog);

// Kinds a literal may mix: duplicates, a setter before its getter, values that look like halves.
note("kinds", describe({ set late(v) {}, x: 1, get late() { return 2; }, get dup() { return 1; }, y: [() => 1, () => 2], get dup() { return 3; },
  f: function named() {}, g: () => {}, t: [undefined, null], async am() {}, *gen() {}, get 7() { return 7; }, ["computed"]: 1, get [Symbol.toStringTag]() { return "T"; } }));
const wide = (0, eval)(`(i) => ({ ${Array.from({ length: 20 }, (_, k) => `get a${k}() { return i + ${k}; }, d${k}: ${k}`).join(", ")}, set a3(v) { this.d3 = v; } })`);
let wideSum = 0;
for (let i = 0; i < 150; i++) { const w = wide(i); w.a3 = i; wideSum += w.a0 + w.a19 + w.d3 + Object.keys(w).length; }
note("wide", `${wideSum} ${describe(wide(1)).length}`);

// Hot reads and writes over old and new objects together.
const mixed = [make(30), o, child, before, Object.freeze(make(31)), { ...make(32) }, make(33)];
delete mixed[6].both;
let total = 0;
for (let i = 0; i < 2000; i++) {
  const object = mixed[i % mixed.length];
  try { object.both = i & 15; } catch (error) { total += 7; }
  const value = object.both;
  total += (typeof value === "number" && value === value ? value : 1) + (object.plain === undefined ? 3 : String(object.plain).length) + (object.viaThis | 0);
}
note("hot mixed", total);
note("unchanged at the end", siblings() === pristine);
console.log(lines.join("\n"));
