// RUN: --jit=off --baseline=off --gc-verify %s gc-workload
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT: control_flow.out

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

let events = "";
function mark(label, value) { events += label; return value; }
function select(v) {
    switch (v) {
        case 5: return "five";
        case false: return "false";
        case -0: return "zero";
        case 0: return "duplicate";
        case "0": return "string";
        case mark("t", 6): return "six";
        case "😀": return "astral";
        default: events += "d";
        case 7: events += "f"; break;
        case 8: return "eight";
        case null: return "null";
    }
    return "end";
}
check(select(0) === "zero" && select("0") === "string" && events === "", "first static match without effects");
check(select(false) === "false" && select(6) === "six" && events === "t", "strict types and effectful case");
events = "";
check(select("😀") === "astral" && select(null) === "null" && events === "tt", "typed lookup after effect");
events = "";
check(select(99) === "end" && events === "tdf", "default fallthrough");

const [a, b] = [1, 2, 3];
const [short, missing, ...none] = [4];
const [firstChar, nextChar] = "😀é";
check(a === 1 && b === 2 && short === 4 && missing === undefined && none.length === 0, "short/extra/rest");
check(firstChar === "😀" && nextChar === "é", "string iterator code points");

function walk(s) {
    let out = "";
    for (const c of s) out += `[${c}]`;
    return out;
}
for (let i=0; i<100; i++) check(walk("éa") === "[é][a]", "Latin-1 for-of");
check(walk("😀é") === "[😀][é]", "astral input after warmup");
const originalIteration = String.prototype[Symbol.iterator];
String.prototype[Symbol.iterator] = function* () { yield "changed"; };
try { check(walk("éa") === "[changed]", "string iterator acquisition is guarded"); }
finally { String.prototype[Symbol.iterator] = originalIteration; }

let calls = "";
const custom = {
    [Symbol.iterator]() {
        calls += "i";
        let index = 0;
        return {
            next() {
                ++index;
                calls += index;
                return { done: index > 3, get value() { calls += "v"; return index; } };
            },
            return() { calls += "r"; return {}; }
        };
    }
};
const [, second] = custom;
check(second === 2 && calls === "i12vr", "elision does not read value, partial pattern closes");
calls = "";
const [head, ...tail] = custom;
check(head === 1 && tail.join() === "2,3" && calls === "i1v2v3v4", "rest drains without close");
calls = "";
let noniterable;
try { [noniterable] = {0: 4}; } catch (e) { noniterable = e instanceof TypeError; }
check(noniterable, "plain object is not iterable");

const target = {};
const keyRef = {toString() { calls += "s"; return "x"; }};
function targetKey() { calls += "k"; return keyRef; }
[target[targetKey()]] = custom;
check(target.x === 1 && calls === "ik1vsr", "assignment captures target before step, then coerces key at store");
calls = "";
for (const value of custom) {
    if (value === 1) continue;
    break;
}
check(calls === "i1v2vr", "for-of exits close except same-loop continue");

const abortToken = {};
let seen;
function* yieldsUndefined() {
    try { yield undefined; yield 4; }
    finally { calls += "g"; }
}
try {
    const [unused = (() => { throw abortToken; })()] = yieldsUndefined();
} catch (e) { seen = e; }
check(seen === abortToken && calls.endsWith("g"), "abrupt default closes and preserves exception");
const grown = [undefined];
const [initial = (grown.push(9), 8), later] = grown;
const empty = [];
const [done = (empty.push(9), 8), sticky] = empty;
check(initial === 8 && later === 9 && done === 8 && sticky === undefined, "live iteration with sticky exhaustion");

const original = Array.prototype[Symbol.iterator];
check(original === Array.prototype.values, "builtin iterator identity");
Array.prototype[Symbol.iterator] = function* () { yield 20; };
const [overridden] = [1, 2];
Array.prototype[Symbol.iterator] = original;
const own = [1, 2];
own[Symbol.iterator] = function* () { yield 30; };
const [customOwn] = own;
delete own[Symbol.iterator];
const [restored] = own;
check(overridden === 20 && customOwn === 30 && restored === 1, "prototype and own iterator overrides");

const moving = {a: 0, b: 0, c: 0};
const visited = [];
for (const key in moving) {
    visited.push(key);
    if (key === "a") { delete moving.b; moving.d = 0; }
}
check(visited.join() === "a,c", "for-in skips deletions and additions");
function keysOfEmpty() { let out = ""; for (const k in {}) out += k; return out; }
check(keysOfEmpty() === "" && keysOfEmpty() === "", "empty snapshot");
Object.prototype.inheritedByEmpty = 1;
try { check(keysOfEmpty() === "inheritedByEmpty", "empty snapshot cannot hide inherited key"); }
finally { delete Object.prototype.inheritedByEmpty; }
const inherited = Object.create({hidden: 1, duplicate: 2});
inherited.first = 1;
inherited.hidden = 2;
inherited.duplicate = 3;
let inheritedKeys = "";
for (const key in inherited) {
    if (key === "first") delete inherited.hidden;
    inheritedKeys += key + ",";
}
check(inheritedKeys === "first,duplicate,hidden,", "deleted own key no longer hides prototype key");
let numericKeys = "";
for (const key in {"10": 0, a: 0, "2": 0}) numericKeys += key + ",";
check(numericKeys === "2,10,a,", "numeric key order");

const sparse = [0, undefined, 2];
Array.prototype[2] = 17;
let sparseKeys = "";
for (const key in sparse) {
    if (key === "0") delete sparse[2];
    sparseKeys += key + ",";
}
let sparseValues = "";
for (const value of sparse) sparseValues += value + ",";
delete Array.prototype[2];
check(sparseKeys === "0,1,2," && sparseValues === "0,undefined,17,", "live sparse inherited key and value");

let initClosure;
const refs = [];
for (let i = 0, initial = () => i; i < 20; ++i) {
    if (i === 0) { initClosure = initial; i = 1; }
    if (i % 3 === 1) refs.push(() => i);
}
check(initClosure() === 0 && refs.map(f => f()).join() === "1,4,7,10,13,16,19", "separate initializer and iteration cells");
const loopRefs = [];
for (const x of [11, 12]) loopRefs.push(() => x);
for (const key in {a: 1, b: 2}) loopRefs.push(() => key);
check(loopRefs.map(f => f()).join() === "11,12,a,b", "for-each capture is per iteration");
const shadow = [1];
let tdz = false;
try { for (let shadow of shadow) { } } catch (e) { tdz = e instanceof ReferenceError; }
check(tdz, "lexical loop RHS sees its own TDZ");

class SubError extends Error { }
const failure = new SubError("detail");
let caught;
try { throw failure; } catch (e) { caught = e; }
check(caught === failure && caught instanceof SubError, "throw preserves Error subclass identity");
function shadowedError() {
    const Error = function () { return abortToken; };
    try { throw new Error(); } catch (e) { return e; }
}
check(shadowedError() === abortToken, "shadowed Error and constructor replacement");
const thrown = {toString() { throw "wrong"; }};
try { throw thrown; } catch (e) { caught = e; }
check(caught === thrown, "throw does not coerce arbitrary object");
console.log("control ok");
