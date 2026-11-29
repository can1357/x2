// RUN: %tiers %s
// RUN: --jit=off --baseline=off --gc-verify %s
// STDOUT: js_native_expandos.out
"use strict";
import "./js_arguments_expandos.js";

function check(ok, label) {
    if (!ok) throw new Error(label);
}
function typeError(body, label) {
    try { body(); } catch (e) {
        if (e instanceof TypeError) return;
        throw new Error(label + ": expected JS TypeError, got " + e);
    }
    throw new Error(label + ": did not throw");
}

const first = Symbol("first"), second = Symbol("second");
const text = "expandoText", hidden = "expandoHidden";
function added(keys) {
    // Ignore pre-existing own properties (notably Error.stack and RegExp.lastIndex).
    return keys.filter(k => k === text || k === hidden || k === first || k === second);
}
function sameKeys(actual, expected) {
    return actual.length === expected.length && actual.every((k, i) => k === expected[i]);
}
function data(d, v, writable, enumerable, configurable) {
    return d !== undefined && d.value === v && d.writable === writable &&
        d.enumerable === enumerable && d.configurable === configurable && !("get" in d);
}

function exercise(family, o) {
    const test = (ok, what) => check(ok, family + ": " + what);
    const desc = k => Object.getOwnPropertyDescriptor(o, k);
    test(Object.isExtensible(o) && added(Reflect.ownKeys(o)).length === 0, "fresh receiver");
    // Insert in mixed order; reflection groups strings ahead of symbols, preserving
    // insertion order *within* each group. A second instance need not share a store.
    o[first] = 17;
    o.expandoText = 19;
    let lastThis, lastValue;
    function getter() { return this; }
    function setter(v) { lastThis = this; lastValue = v; }
    Object.defineProperty(o, second, { get: getter, set: setter, configurable: true });
    Object.defineProperty(o, hidden, { value: 23, configurable: true });
    test(o[first] === 17 && o.expandoText === 19 && o[hidden] === 23, "data reads");
    test(data(desc(first), 17, true, true, true) && data(desc(text), 19, true, true, true) &&
        data(desc(hidden), 23, false, false, true), "data descriptors");
    const a = desc(second);
    test(a && a.get === getter && a.set === setter && !a.enumerable && a.configurable &&
        !("value" in a) && !("writable" in a), "accessor descriptor");
    test(Object.hasOwn(o, text) && Object.hasOwn(o, second) && first in o && hidden in o, "membership");
    test(sameKeys(added(Reflect.ownKeys(o)), [text, hidden, first, second]), "ownKeys");
    test(sameKeys(added(Object.getOwnPropertyNames(o)), [text, hidden]), "own names");
    test(sameKeys(added(Object.getOwnPropertySymbols(o)), [first, second]), "own symbols");
    test(sameKeys(added(Object.keys(o)), [text]), "enumerable strings");
    o[second] = 29;
    test(o[second] === o && lastThis === o && lastValue === 29, "accessor this");
    const receiver = {};
    test(Reflect.get(o, second, receiver) === receiver && Reflect.set(o, second, 31, receiver) &&
        lastThis === receiver && lastValue === 31, "explicit receiver");
    test(delete o.expandoText && delete o[first] && !(text in o) && !(first in o) &&
        desc(text) === undefined && !Object.hasOwn(o, first), "deletion");
    o.expandoText = 37;
    o[first] = 41;
    test(sameKeys(added(Reflect.ownKeys(o)), [hidden, text, second, first]), "re-insertion order");
    test(Object.preventExtensions(o) === o && !Object.isExtensible(o), "preventExtensions");
    o.expandoText = 43;
    test(o.expandoText === 43 && !Reflect.set(o, "newText", 1) &&
        !Reflect.defineProperty(o, Symbol("new"), { value: 1 }), "non-extensible writes");
    typeError(() => { o.newText = 1; }, family + ": strict add");
    typeError(() => Object.defineProperty(o, "newText", { value: 1 }), family + ": define");
    test(Object.freeze(o) === o && Object.isFrozen(o), "freeze");
    const frozenAccessor = desc(second);
    test(frozenAccessor.get === getter && frozenAccessor.set === setter &&
        !frozenAccessor.enumerable && !frozenAccessor.configurable, "freeze preserves accessor");
    test(data(desc(hidden), 23, false, false, false), "freeze preserves non-enumerability");
    test(data(desc(text), 43, false, true, false) && data(desc(first), 41, false, true, false), "frozen descriptors");
    test(!Reflect.defineProperty(o, text, { writable: true }) && !Reflect.deleteProperty(o, second), "frozen reflect");
    typeError(() => { o[first] = 0; }, family + ": strict overwrite");
    typeError(() => { delete o.expandoText; }, family + ": strict delete");
    o[second] = 47;
    test(lastThis === o && lastValue === 47, "frozen accessor still calls its setter");
}

const map = new Map(), set = new Set(), wm = new WeakMap(), ws = new WeakSet();
const retained = {};
exercise("Map", map);
exercise("Set", set);
exercise("WeakMap", wm);
exercise("WeakSet", ws);
map.set("x", 2); set.add(3); wm.set(retained, 5); ws.add(retained);
check(map.get("x") === 2 && set.has(3) && wm.get(retained) === 5 && ws.has(retained), "frozen collection contents");
exercise("Promise", Promise.resolve(1));
const date = new Date(0);
exercise("Date", date);
date.setTime(2);
check(date.getTime() === 2, "frozen Date internal time");
const re = /x/g;
re.lastIndex = 1;
exercise("RegExp", re);
check(data(Object.getOwnPropertyDescriptor(re, "lastIndex"), 1, false, false, false), "frozen RegExp.lastIndex");
exercise("ArrayBuffer", new ArrayBuffer(4));
exercise("SharedArrayBuffer", new SharedArrayBuffer(4));
exercise("DataView", new DataView(new ArrayBuffer(4)));
exercise("empty Uint8Array", new Uint8Array(0));
// A nonempty integer-indexed exotic cannot be frozen. Invalid canonical numeric
// keys cannot escape to the ordinary property store; a noncanonical spelling can.
const bytes = new Uint8Array(1);
bytes[0] = 258; bytes["-0"] = 9; bytes["01"] = 7; bytes[first] = 11;
check(bytes[0] === 2 && bytes["01"] === 7 && bytes[first] === 11 && !("-0" in bytes), "typed keys");
check(!Reflect.defineProperty(bytes, "1", { value: 3 }) && !Reflect.deleteProperty(bytes, "0"), "integer index constraints");
check(sameKeys(Reflect.ownKeys(bytes), ["0", "01", first]), "typed own keys");
typeError(() => Object.freeze(bytes), "freeze nonempty typed array");
bytes[0] = 5;
check(bytes[0] === 5 && !Object.isFrozen(bytes) && !Object.isExtensible(bytes), "typed integrity after failed freeze");

exercise("Map Iterator", map.entries());
exercise("Set Iterator", set.values());
exercise("Array Iterator", [1].entries());
exercise("typed Array Iterator", bytes.values());
exercise("String Iterator", "ab"[Symbol.iterator]());
exercise("RegExp String Iterator", "x".matchAll(/x/g));
function* ordinary() { yield 7; }
async function* asynchronous() { yield 11; }
const gen = ordinary();
exercise("Generator", gen);
check(gen.next().value === 7, "frozen generator still advances");
exercise("AsyncGenerator", asynchronous());
const err = new TypeError("expando", { cause: 13 });
exercise("TypeError", err);
check(err.message === "expando" && err.cause === 13 && typeof err.stack === "string", "Error fields");
class CustomError extends RangeError {}
exercise("Error subclass", new CustomError("sub"));
exercise("AggregateError", new AggregateError([], "aggregate"));
exercise("SuppressedError", new SuppressedError(1, 2, "suppressed"));
exercise("DOMException", new DOMException("dom", "AbortError"));
exercise("WeakRef", new WeakRef(retained));
exercise("FinalizationRegistry", new FinalizationRegistry(() => {}));
exercise("DisposableStack", new DisposableStack());
exercise("AsyncDisposableStack", new AsyncDisposableStack());
exercise("boxed String", new String("xy"));
exercise("boxed Number", new Number(7));
exercise("boxed Boolean", new Boolean(false));
exercise("arguments", (function () { return arguments; })(1, 2));
exercise("Intl.NumberFormat", new Intl.NumberFormat("en-US"));
exercise("Intl.Locale", new Intl.Locale("en-US"));
exercise("WebAssembly.Global", new WebAssembly.Global({ value: "i32", mutable: true }, 1));

const ordered = new Map();
ordered[first] = 1; ordered.alpha = 2; ordered[12] = 3; ordered[2] = 4; ordered.beta = 5;
check(sameKeys(Reflect.ownKeys(ordered), ["2", "12", "alpha", "beta", first]), "index/string/symbol order");
// The same access sites are warmed, then used after transitions: absent -> data ->
// accessor -> deleted; an own method shadowing a builtin must not pollute its sibling.
function read(o) { let n = 0; for (let i = 0; i < 256; i++) n += o.hot === undefined ? 0 : o.hot; return n; }
function store(o) { for (let i = 0; i < 256; i++) o.hot = i; }
function callHas(o) { let n = 0; for (let i = 0; i < 256; i++) if (o.has("key")) n++; return n; }
const hot = new Map(), sibling = new Map();
check(read(hot) === 0 && callHas(hot) === 0, "warm misses and native method");
store(hot);
check(read(hot) === 255 * 256 && read(sibling) === 0, "warm own data and independent instance");
let calls = 0;
Object.defineProperty(hot, "hot", { configurable: true, get() { return 5; }, set(v) { calls += v; } });
store(hot);
check(read(hot) === 5 * 256 && calls === 255 * 256 / 2, "hot accessor replaces cached data");
hot.has = function () { return this === hot; };
check(callHas(hot) === 256 && callHas(sibling) === 0, "own method shadows cached builtin");
delete hot.has; delete hot.hot;
check(callHas(hot) === 0 && read(hot) === 0, "deletion invalidates hot sites");
store(hot);
Object.freeze(hot);
typeError(() => store(hot), "freeze invalidates cached store");
check(hot.hot === 255, "cached store did not mutate frozen data");
// The picker caches a derived index directly on a Map using a private symbol.
// Equal descriptions are not equal keys; switching receivers or descriptors
// after training must not retrieve a stale derived index.
const indexKey = Symbol("derived"), unrelated = Symbol("derived");
function cachedIndex(m, k) { return m[k]; }
const aMap = new Map(), bMap = new Map();
const aIndex = { size: 1 }, bIndex = { size: 2 };
for (let i = 0; i < 128; i++) check(cachedIndex(aMap, indexKey) === undefined, "symbol miss");
aMap[indexKey] = aIndex; bMap[indexKey] = bIndex;
for (let i = 0; i < 128; i++) {
    check(cachedIndex(aMap, indexKey) === aIndex && cachedIndex(bMap, indexKey) === bIndex &&
        cachedIndex(aMap, unrelated) === undefined, "live symbol entry");
}
Object.defineProperty(aMap, indexKey, {get() { return this; }, configurable: true});
check(cachedIndex(aMap, indexKey) === aMap && cachedIndex(bMap, indexKey) === bIndex, "reconfigured symbol");
const child = Object.create(aMap);
check(child[indexKey] === child && Reflect.get(aMap, indexKey, child) === child, "inherited native getter");
delete aMap[indexKey];
check(cachedIndex(aMap, indexKey) === undefined, "deleted derived index");
console.log("native expandos ok");
