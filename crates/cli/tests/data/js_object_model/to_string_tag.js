// RUN: %tiers %s
// STDOUT-FILE: to_string_tag.out
// `Object.prototype.toString` over the builtin values (their builtin tag or the
// `Symbol.toStringTag` their prototypes or namespaces carry) and those tag properties'
// descriptors. The expected output is node's.
"use strict";

const T = Symbol.toStringTag;
const tagOf = (v) => Object.prototype.toString.call(v);
const describe = (o) => {
    const d = Object.getOwnPropertyDescriptor(o, T);
    if (!d) return "none";
    return "get" in d
        ? [typeof d.get, typeof d.set, d.enumerable, d.configurable, d.get && d.get.name]
        : [d.value, d.writable, d.enumerable, d.configurable];
};

class SubU8 extends Uint8Array {}
class SubMap extends Map {}
class SubRe extends RegExp {}
const values = {
    Int8Array: new Int8Array(1), Uint8Array: new Uint8Array(1), Uint8ClampedArray: new Uint8ClampedArray(1),
    Int16Array: new Int16Array(1), Uint16Array: new Uint16Array(1), Int32Array: new Int32Array(1),
    Uint32Array: new Uint32Array(1), Float32Array: new Float32Array(1), Float64Array: new Float64Array(1),
    BigInt64Array: new BigInt64Array(1), BigUint64Array: new BigUint64Array(1), SubU8: new SubU8(1),
    Map: new Map(), SubMap: new SubMap(), Set: new Set(), WeakMap: new WeakMap(), WeakSet: new WeakSet(),
    WeakRef: new WeakRef({}), FinalizationRegistry: new FinalizationRegistry(() => {}),
    Promise: Promise.resolve(), ArrayBuffer: new ArrayBuffer(1), SharedArrayBuffer: new SharedArrayBuffer(1),
    DataView: new DataView(new ArrayBuffer(1)), Symbol: Symbol("x"), SymbolObject: Object(Symbol("x")), BigInt: 1n,
    JSON, Math, Reflect, Atomics, Intl,
    generator: (function* () {})(), asyncGenerator: (async function* () {})(),
    MapIterator: new Map().keys(), SetIterator: new Set().values(), ArrayIterator: [].values(),
    StringIterator: ""[Symbol.iterator](), RegExpStringIterator: "a".matchAll(/a/g),
    Collator: new Intl.Collator(), NumberFormat: new Intl.NumberFormat(), DateTimeFormat: new Intl.DateTimeFormat(),
    RegExp: /a/, SubRe: new SubRe("a"), Date: new Date(0), Error: new Error("x"), TypeError: new TypeError("x"),
    Boolean: new Boolean(true), Number: new Number(1), String: new String("a"), Array: [],
    arguments: (function () { return arguments; })(), Function: function () {}, Arrow: () => {}, Class: class {},
    Null: null, Undefined: undefined, Plain: {}, NullProto: Object.create(null),
    RegExpPrototype: RegExp.prototype, DatePrototype: Date.prototype, ErrorPrototype: Error.prototype,
    TypedArrayPrototype: Object.getPrototypeOf(Uint8Array.prototype), Uint8ArrayPrototype: Uint8Array.prototype,
    MapPrototype: Map.prototype, PromisePrototype: Promise.prototype,
    IteratorPrototype: Object.getPrototypeOf(Object.getPrototypeOf([].values())),
};
for (const [name, value] of Object.entries(values)) console.log(name, tagOf(value));

const holders = {
    JSON, Math, Atomics, Reflect, Intl, Map: Map.prototype, Set: Set.prototype, Promise: Promise.prototype,
    ArrayBuffer: ArrayBuffer.prototype, DataView: DataView.prototype, Symbol: Symbol.prototype,
    BigInt: BigInt.prototype, WeakMap: WeakMap.prototype, WeakRef: WeakRef.prototype,
    TypedArray: Object.getPrototypeOf(Uint8Array.prototype), Uint8Array: Uint8Array.prototype,
    MapIterator: Object.getPrototypeOf(new Map().keys()), ArrayIterator: Object.getPrototypeOf([].values()),
    Iterator: Object.getPrototypeOf(Object.getPrototypeOf([].values())),
    Collator: Intl.Collator.prototype,
};
for (const [name, holder] of Object.entries(holders)) console.log(name, JSON.stringify(describe(holder)));

const getter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), T).get;
console.log("typed array getter", getter.call(new Int16Array(1)), getter.call(new SubU8(1)), getter.call({}),
    getter.call(3), getter.call(new ArrayBuffer(1)), new SubU8(1)[T], Uint8Array.prototype[T]);

const iteratorPrototype = Object.getPrototypeOf(Object.getPrototypeOf([].values()));
const own = Object.create(iteratorPrototype);
console.log("iterator tag", iteratorPrototype[T], own[T], tagOf(own));
own[T] = "Mine";
console.log("iterator tag set", own[T], tagOf(own), JSON.stringify(describe(own)), iteratorPrototype[T]);
try {
    iteratorPrototype[T] = "x";
    console.log("iterator prototype set", iteratorPrototype[T]);
} catch (e) {
    console.log("iterator prototype set throws", e.constructor.name);
}
const replaced = { [T]: "Custom" };
console.log("custom tags", tagOf(replaced), tagOf(Object.defineProperty(new Map(), T, { value: "M2" })), tagOf(Object.defineProperty([], T, { value: "Arr" })));
