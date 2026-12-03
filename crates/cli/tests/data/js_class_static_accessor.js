// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --gc-stress %s
// STDOUT-FILE: js_class_static_accessor.js.out

// Reads of a constructor's own accessor property in loops hot enough to be cached and
// compiled: the getter's `this`, a getter replaced, redefined as data, deleted (an inherited
// one then answers), a setter alone, a getter that throws or redefines itself, a subclass
// receiver at the same site, and a native class's accessor. The expected output is node's.
"use strict";
const { EventEmitter } = require("node:events");
const out = [];
let calls = 0;
class Base {
    static get kind() { calls++; return `base:${this.name}`; }
    static get shared() { return `shared:${this.name}`; }
}
class Mid extends Base {
    static #count = 0;
    static get kind() { calls++; return `mid:${this.name}:${Mid.#count++ & 1}`; }
    static set only(value) { out.push(`set ${value}`); }
    static get boom() { throw new RangeError("boom"); }
    static get once() {
        Object.defineProperty(this, "once", { value: "data now", configurable: true });
        return "getter once";
    }
}
class Leaf extends Mid {}
function read(C) { return C.kind; }
function probe(C) {
    let boom;
    try { boom = C.boom; } catch (error) { boom = error.constructor.name; }
    return `${read(C)} ${C.shared} ${C.only} ${boom} ${C.once}`;
}
function rounds(label, n = 40) {
    let last;
    for (let i = 0; i < n; i++) {
        last = `${probe(Mid)} | ${probe(Leaf)} | ${read(Base)}`;
        Mid.only = i;
    }
    out.push(`${label}: ${last} calls=${calls} sets=${out.filter(line => line.startsWith("set ")).length}`);
}
rounds("initial");
Object.defineProperty(Mid, "kind", { get() { calls++; return `replaced:${this.name}`; }, configurable: true });
rounds("replaced getter");
Object.defineProperty(Mid, "kind", { get: undefined, configurable: true });
rounds("no getter");
Object.defineProperty(Mid, "kind", { value: "data", writable: true, configurable: true });
rounds("data");
Mid.kind = "assigned";
rounds("assigned");
delete Mid.kind;
rounds("deleted");
Object.defineProperty(Leaf, "kind", { get() { calls++; return `leaf:${this.name}`; }, configurable: true });
rounds("leaf own");

let defaults = 0;
for (let i = 0; i < 40; i++) {
    if (i === 20) EventEmitter.defaultMaxListeners = 7;
    defaults += EventEmitter.defaultMaxListeners;
}
EventEmitter.defaultMaxListeners = 10;
class Sub extends EventEmitter {}
out.push(`native: ${defaults} ${Sub.defaultMaxListeners} ${Object.getOwnPropertyDescriptor(EventEmitter, "defaultMaxListeners").get.call(undefined)}`);
console.log(out.filter(line => !line.startsWith("set ")).join("\n"));
