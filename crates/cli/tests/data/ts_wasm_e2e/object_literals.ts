// RUN: --jit=off --baseline=off --gc-verify %s gc-workload
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=off --baseline=always %s
// STDOUT: object_literals.out

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

let log = "";
function mark(label, value) { log += label; return value; }
function literal(v) {
    return {a: mark("a", v), ...{b() { return this.a; }, 2: mark("b", 2), a: mark("c", v + 1)}, a: mark("d", v + 2)};
}
const first = literal(1), second = literal(4);
check(first.b() === 3 && second.b() === 6 && first.b !== second.b, "method and static spread shape");
check(log === "abcdabcd" && Object.keys(first).join() === "2,a,b", "static spread evaluation and overwrite order");

const key = {toString() { return mark("k", "computed"); }};
log = "";
const computed = {[key]: mark("v", 8), ["m"]() { return this.computed; }};
check(computed.m() === 8 && computed.m.name === "m" && log === "kv", "computed key evaluation");

log = "";
let source;
source = {
    omitted: 8,
    get 10() { return mark("a", 10); },
    get 2() { delete source.omitted; source.added = 6; return mark("b", 2); },
    get z() { return mark("c", {value: 4}); }
};
const copy = {x: 1, ...source, x: 7, ...null, ...undefined, ...false};
check(log === "bac" && copy.z.value === 4 && copy.x === 7, "getters once and in JS own-key order");
check(Object.keys(copy).join() === "2,10,x,z", "spread snapshots keys before getters");

let hits = 0;
const proto = {
    get x() { hits++; return this.backing; },
    set x(v) { hits += 10; this.backing = v + 1; }
};
const inherited = {__proto__: proto, backing: 0};
let sum = 0;
for (let i = 0; i < 128; i++) { inherited.x = i; sum += inherited.x; }
check(hits === 1408 && sum === 8256 && !Object.hasOwn(inherited, "x"), "inherited accessor receiver");
check("x" in inherited && hits === 1408, "presence does not evaluate a getter");
check(Object.keys({...inherited}).join() === "backing", "spread does not copy inherited properties");
const opt = Symbol("option"), hidden = Symbol("hidden");
class Options { [opt] = 23; }
const options = new Options();
Object.defineProperty(options, hidden, {value: 42});
const copiedOptions = {__proto__: null, ...options};
check(copiedOptions[opt] === 23 && !Object.hasOwn(copiedOptions, hidden), "spread copies enumerable own symbols from class instances");
const fallback = {["__proto__"]: 9, "__proto__": null, a: 1, a: 7};
check(Object.getPrototypeOf(fallback) === null && fallback.__proto__ === 9 && fallback.a === 7,
      "prototype setter is distinct from a computed key");
const __proto__ = proto;
check(Object.getPrototypeOf({__proto__: __proto__}) === proto &&
      Object.hasOwn({__proto__}, "__proto__"), "proto shorthand is an own property");
const initialized = {__proto__: proto, ...{x: 5}};
const replaced = {get x() { return mark("bad", 1); }, ...{x: 7}};
const reset = {get x() { return 3; }, x: 1, set x(v) { this.backing = v; }};
reset.x = 5;
check(initialized.x === 5 && hits === 1408 && replaced.x === 7 && log === "bac" &&
      reset.x === undefined && reset.backing === 5, "definitions replace accessor descriptors without calling setters");

const sparse = {...[, undefined, 3]};
const text = {..."😀"};
check(Object.keys(sparse).join() === "1,2" && sparse[1] === undefined &&
      text[0].charCodeAt(0) === 0xd83d && text[1].charCodeAt(0) === 0xde00, "sparse and UTF-16 spread");
const symbol = {...{[Symbol.iterator]() { return 10; }}};
check(symbol[Symbol.iterator]() === 10 && Object.keys(symbol).length === 0, "spread preserves a symbol key");

function previous() {
    let value = {a: 42};
    const input = {a: 3};
    value = {...input, previous: value.a};
    return value.previous;
}
const row = {aa: 1, bb: 2};
function assignRow() { return Object.assign({}, row); }
const independent = assignRow(); independent.aa = 7;
check(row.aa === 1 && independent.bb === 2, "assign does not alias source values");
let writes = 0;
Object.defineProperty(Object.prototype, "bb", {configurable: true, set(v) { writes += this.aa + v; }});
const intercepted = assignRow();
check(writes === 3 && !Object.hasOwn(intercepted, "bb") && ({...row}).bb === 2, "assign rechecks inherited setter; spread ignores it");
delete Object.prototype.bb;
const numeric = {}; numeric.x = 3; numeric["9"] = 4; numeric["1"] = 5;
check(Object.keys({...numeric}).join() === "1,9,x" && Object.keys(Object.assign({}, numeric)).join() === "1,9,x", "numeric dynamic shape order");
check(previous() === 42, "literal initialization does not set assignment target early");
console.log("object literals ok");
