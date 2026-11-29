// RUN: --jit=off --baseline=off --gc-verify %s gc-workload
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=off --baseline=always %s

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

function hot(n: number): number {
    const map = new Map() as any;
    const set = new Set() as any;
    const stack = [];
    let sum = 0;
    for (let i = 0; i < n; i++) {
        const key = i & 31;
        map.set(key, i, "ignored");
        set.add(key, "ignored");
        if (set.has(key, "ignored") && map.has(key)) sum += map.get(key, "ignored");
        if (i & 1) {
            check(map.delete(key) && !map.delete(key), "map deletes once");
            check(set.delete(key, false) && !set.delete(key), "set deletes once");
        }
        stack.push(i);
    }
    check(stack.unshift(-2, -1) === n + 2 && stack.shift() === -2, "bulk shift");
    check(stack.splice(64, 3, 1000, 1001).join() === "63,64,65", "bulk splice removed");
    check(stack.length === n && stack[64] === 1000 && stack[66] === 66, "bulk splice tail");
    stack.length = 512;
    stack[400] = undefined;
    check(stack.length === 512 && (400 in stack) && !(399 in stack), "bulk sparse resize");
    stack.length = 2;
    check(stack.join() === "-1,0", "bulk shrink");
    return sum + map.size + set.size;
}

const m = new Map([["seed", 7]], "ignored") as any;
check(m.set() === m && m.has() && m.get() === undefined, "missing map inputs");
check(m.set("missing") === m && m.has("missing") && m.get("missing") === undefined, "missing value");
check(m.set(NaN, 8) === m && m.get(0 / 0) === 8, "NaN map key");
m.set(-0, 9);
check(m.get(0) === 9 && 1 / [...m.keys("ignored")][4] === Infinity, "normalized zero key");
const box = { total: 0 };
m.forEach(function(this: any, value) {
    if (value !== undefined) this.total += value;
}, box, "ignored");
check(box.total === 24, "Map forEach thisArg");
check(m.clear("ignored") === undefined && m.size === 0, "zero-arg native ignores extras");

const s = new Set() as any;
check(s.add() === s && s.has() && s.delete() && !s.has(), "missing set argument");
s.add("x").add("x");
check(s.size === 1 && [...s.values("ignored")].join() === "x", "set insertion order");

Array.prototype[1] = "inherited";
const inheritedMap = new Map([["inherited entry", ,]]);
const inheritedSet = new Set([7, ,]);
delete Array.prototype[1];
check(inheritedMap.get("inherited entry") === "inherited" && inheritedSet.has("inherited"),
      "collection constructors read inherited array slots");

const arrayIterator = Array.prototype[Symbol.iterator];
Array.prototype[Symbol.iterator] = function() {
    let done = false;
    return { next() {
        if (done) return { done: true };
        done = true;
        return { done: false, value: "custom" };
    } };
};
const custom = new Set([1, 2]);
Array.prototype[Symbol.iterator] = arrayIterator;
check(custom.size === 1 && custom.has("custom"), "constructor honors iterator replacement");

check(String(undefined) === "undefined" && String(null) === "null", "nullish strings");
check(String(true) === "true" && String(false) === "false", "boolean strings");
check(String(-0) === "0" && String(NaN) === "NaN", "signed zero and NaN");
check(String(Infinity) === "Infinity" && String(-Infinity) === "-Infinity", "infinity strings");
check(String(-70368744177663) === "-70368744177663", "negative immediate integer");
check(String(1e-6) === "0.000001" && String(1e-7) === "1e-7" && String(1e21) === "1e+21",
      "decimal exponent boundaries");
check(String("\uD800") === "\uD800", "lone surrogate unchanged");
let conversions = 0;
check(String({ toString() { conversions++; return "verbatim"; } }) === "verbatim" && conversions === 1,
      "observable object conversion");

// The same size-read site observes a mutating table, then a guest accessor. Neither
// the result nor the receiver's getset descriptor can be treated as a constant.
const measured = new Map();
let reads = 0;
const other = { get size() { return ++reads; } };
function sizes(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        measured.set(i, true);
        const receiver = i < 96 ? measured : other;
        sum += receiver.size;
    }
    return sum;
}
check(sizes(128) === (96 * 97 + 32 * 33) / 2 && reads === 32, "guarded collection size");

check(hot(160) === 12752, "hot collection sum");
// STDOUT: collection natives ok
console.log("collection natives ok");
