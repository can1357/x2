"use strict";

function args() { return arguments; }
function check(ok, label) { if (!ok) throw new Error("strict arguments: " + label); }
function same(a, b) { return a.length === b.length && a.every((v, i) => v === b[i]); }
function throwsTypeError(f) {
    try { f(); } catch (e) { return e instanceof TypeError; }
    return false;
}
const d = Object.getOwnPropertyDescriptor;
const iter = Symbol.iterator;
const a = args(2, 3);
check(!Array.isArray(a) && Object.getPrototypeOf(a) === Object.prototype, "brand and prototype");
check(String(a) === "[object Arguments]", "ordinary primitive conversion");
check(same(Reflect.ownKeys(a), ["0", "1", "length", "callee", iter]) && same(Object.keys(a), ["0", "1"]), "initial keys");
function enumerable(o) { const result = []; for (const k in o) result.push(k); return result; }
check(same(enumerable(a), ["0", "1"]), "enumerate virtual indices");
check(d(a, 0).value === 2 && d(a, 0).writable && d(a, 0).enumerable && d(a, 0).configurable, "initial index");
for (const [k, v] of [["length", 2], [iter, Array.prototype.values]]) {
    const desc = d(a, k);
    check(desc.value === v && desc.writable && !desc.enumerable && desc.configurable, "initial data property");
}
const poison = d(a, "callee");
check(typeof poison.get === "function" && poison.set === poison.get && d(args(), "callee").get === poison.get &&
    !("value" in poison) && !poison.enumerable && !poison.configurable, "callee descriptor");
check("callee" in a && throwsTypeError(() => a.callee) && throwsTypeError(() => { a.callee = 1; }), "callee access");
check(!Reflect.deleteProperty(a, "callee") && !Reflect.defineProperty(a, "callee", { value: 0 }), "callee restriction");
check(Reflect.defineProperty(a, "callee", { get: poison.get, set: poison.set }), "compatible callee redefine");

const it = a[iter]();
check(it.next().value === 2, "first index before mutation");
const s = Symbol("key");
let keys = 0;
const key = { [Symbol.toPrimitive](hint) { check(hint === "string", "ToPropertyKey hint"); ++keys; return s; } };
a[key] = "value";
check(a[key] === "value" && key in a && keys === 3, "ToPropertyKey exactly once");
let reads = 0;
Object.defineProperty(a, "1", { get() { ++reads; return this === a ? 7 : 8; }, enumerable: false });
a[4] = 11;
check(a.length === 2 && a[4] === 11 && reads === 0, "adding indices does not grow length");
a.length = 3;
check(it.next().value === 7 && !it.next().done && it.next().done && reads === 1, "iterator observes descriptor and length changes");
check(Reflect.get(a, "1", {}) === 8 && reads === 2, "explicit getter receiver");
check(delete a[0] && delete a[0] && !(0 in a) && d(a, "0") === undefined, "deleted index stays absent");
check(same([...a], [undefined, 7, undefined]), "spread observes holes and getters");
function collect(...values) { return values; }
check(same(collect.apply(null, a), [undefined, 7, undefined]), "apply reads index properties");
check(same(Reflect.apply(collect, null, a), [undefined, 7, undefined]), "Reflect.apply reads index properties");
a[iter] = function* () { yield this[4]; };
check(same(collect(...a), [11]) && same([...a], [11]), "call and array spread use own iterator");
check(same(Object.keys(a), ["4"]) && same(Reflect.ownKeys(a), ["1", "4", "length", "callee", iter, s]), "materialized keys");
check(same(enumerable(a), ["4"]), "enumerate materialized indices");
check(delete a[key] && keys === 4 && !Object.hasOwn(a, s), "delete computed symbol");
check(delete a[iter] && !(iter in a) && throwsTypeError(() => [...a]), "deleted iterator has no Python fallback");
check(same(Array.from(a), [undefined, 7, undefined]), "Array.from uses array-like fallback");
check(delete a.length && !("length" in a) && a[4] === 11 && a.length === undefined, "deleted length stays absent");
check(collect.apply(null, a).length === 0, "apply with missing length");

const b = args(5);
check(delete b[0] && !Object.hasOwn(b, 0) && same([...b], [undefined]), "first mutation deletes a virtual index");
b[0] = 6;
Object.preventExtensions(b);
check(!Reflect.set(b, "1", 9) && Reflect.set(b, "0", 10), "nonextensible indices");
Object.freeze(b); Object.freeze(b);
check(Object.isFrozen(b) && !Reflect.set(b, "0", 12) && !Reflect.set(b, "length", 2) &&
    !Reflect.deleteProperty(b, iter) && d(b, 0).value === 10 && !d(b, iter).configurable, "frozen indices and iterator");
const c = Object.freeze(args(9));
check(same([...c], [9]) && Object.isFrozen(c) && !Reflect.deleteProperty(c, "length"), "freeze as first mutation");
