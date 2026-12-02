// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always --deopt-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: primitive wrappers ok

import { inspect, types } from 'node:util';

// Expected behavior from Bun 1.4.5, including its distinct inspect formatters.
function check(ok, label) { if (!ok) throw new Error(label); }
function throws(f, name, label, message) {
    try { f(); }
    catch (e) {
        check(e.name === name && (message === undefined || e.message === message), `${label}: ${e}`);
        return;
    }
    throw new Error(`${label}: expected ${name}`);
}

const sym = Symbol('boxed');
const big = 12345n;
const cases = [
    [big, BigInt, 'BigInt', types.isBigIntObject, '', ''],
    [sym, Symbol, 'Symbol', types.isSymbolObject, '', ''],
    [12, Number, 'Number', types.isNumberObject, '', ''],
    ['ok', String, 'String', types.isStringObject, '0,1', '0,1,length'],
    [false, Boolean, 'Boolean', types.isBooleanObject, '', ''],
];

function checkWrapper(primitive, ctor, tag, isObject, enumerable, own) {
    const o = Object(primitive);
    check(typeof o === 'object' && o instanceof ctor && o instanceof Object, `${tag} instanceof`);
    check(Object.getPrototypeOf(o) === ctor.prototype && Object.getPrototypeOf(primitive) === ctor.prototype, `${tag} prototype`);
    check(Object.prototype.toString.call(o) === `[object ${tag}]`, `${tag} tag`);
    check(o.valueOf() === primitive && o == primitive && primitive == o && o !== primitive, `${tag} equality`);
    check(Object.is(o, o) && !Object.is(o, primitive) && !Object.is(o, Object(primitive)) && o != Object(primitive), `${tag} identity`);
    check(isObject(o) && types.isBoxedPrimitive(o) && !isObject(primitive) && !isObject(Object.create(ctor.prototype)), `${tag} brand`);
    for (const boxed of [new Object(primitive), Object.prototype.valueOf.call(primitive)]) {
        check(boxed !== o && Object.getPrototypeOf(boxed) === ctor.prototype && boxed.valueOf() === primitive, `${tag} ToObject`);
    }
    check(Object.prototype.valueOf.call(o) === o && Object(o) === o, `${tag} ToObject identity`);
    check(Object.keys(o).join() === enumerable && Reflect.ownKeys(o).join() === own, `${tag} keys`);
    check(!Object.hasOwn(o, 'valueOf') && 'valueOf' in o && !('missing' in o), `${tag} inherited method`);
    throws(() => Reflect.ownKeys(primitive), 'TypeError', `${tag} primitive Reflect.ownKeys`);
    throws(() => 'valueOf' in primitive, 'TypeError', `${tag} primitive in`);
    const symbolKey = Symbol('key');
    const boxedKey = Object(symbolKey);
    o.extra = 7;
    o[boxedKey] = 8;
    check(o.extra === 7 && o[symbolKey] === 8 && o[boxedKey] === 8 && boxedKey in o, `${tag} expandos`);
    check(Object.keys(o).at(-1) === 'extra' && Reflect.ownKeys(o).at(-1) === symbolKey, `${tag} own expando keys`);
    check(Object.assign(primitive, { extra: 7 }).extra === 7, `${tag} assign box`);
    const other = Object(primitive);
    const map = new Map([[o, 1], [primitive, 2], [other, 3]]);
    const set = new Set([o, primitive, other]);
    check(map.size === 3 && map.get(o) === 1 && map.get(primitive) === 2 && map.get(other) === 3, `${tag} Map keys`);
    check(set.size === 3 && set.has(o) && set.has(primitive) && !set.has(Object(primitive)), `${tag} Set keys`);
    if (ctor === Symbol) {
        throws(() => structuredClone({ o }), 'DataCloneError', 'Symbol wrapper cannot be cloned', 'The object can not be cloned.');
    } else {
        const copied = structuredClone([o, o]);
        check(copied[0] !== o && copied[0] === copied[1] && copied[0] instanceof ctor && copied[0].valueOf() === primitive,
            `${tag} clone identity and data`);
        check(Object.keys(copied[0]).join() === enumerable && Reflect.ownKeys(copied[0]).join() === own, `${tag} clone ignores expandos`);
    }
}
for (const row of cases) for (let i = 0; i < 12; i++) checkWrapper(...row);
throws(() => Object.prototype.valueOf.call(null), 'TypeError', 'valueOf null');
throws(() => Object.prototype.valueOf.call(undefined), 'TypeError', 'valueOf undefined');

function bigintOps(o) {
    return o + '' === '12345' && String(o) === '12345' && Number(o) === 12345 && o + 1n === 12346n && -o === -12345n;
}
const b = Object(big);
for (let i = 0; i < 40; i++) check(bigintOps(b), 'BigInt ToPrimitive, ToString and ToNumeric');
check(BigInt.prototype.toString.call(b, 16) === '3039' && BigInt.prototype.valueOf.call(b) === big, 'BigInt branded methods');
check(BigInt.prototype.toLocaleString.call(b, 'en-US') === '12,345', 'BigInt locale string');
check(Object(1n) == true && Object(1n) == 1 && Object(1n) == '1', 'BigInt abstract equality');
throws(() => +b, 'TypeError', 'BigInt ToNumber');
throws(() => BigInt.prototype.valueOf.call(Object.create(BigInt.prototype)), 'TypeError', 'BigInt receiver brand');
throws(() => JSON.stringify({ nested: b }), 'TypeError', 'BigInt JSON', 'JSON.stringify cannot serialize BigInt.');
throws(() => JSON.stringify(1, () => Object(1n)), 'TypeError', 'BigInt JSON replacer', 'JSON.stringify cannot serialize BigInt.');
b.toJSON = function () { check(this === b, 'toJSON receiver'); return String(this); };
check(JSON.stringify(b) === '"12345"', 'BigInt toJSON');
delete b.toJSON;
check(Bun.escapeHTML(Object(1n)) === '1' && Bun.escapeHTML(Object(1n << 70n)) === '1180591620717411303424', 'BigInt escapeHTML');

const s = Object(sym);
const symbolDesc = Object.getOwnPropertyDescriptor(Symbol.prototype, 'description').get;
check(Symbol.prototype.toString.call(s) === 'Symbol(boxed)' && Symbol.prototype.valueOf.call(s) === sym, 'Symbol branded methods');
check(s.description === 'boxed' && symbolDesc.call(s) === 'boxed' && Object(Symbol()).description === undefined, 'Symbol description');
check(Symbol.prototype[Symbol.toPrimitive].call(s, 'number') === sym, 'Symbol default toPrimitive');
check(!Reflect.set(s, Symbol.toPrimitive, () => 'no'), 'Symbol inherited toPrimitive not writable');
check(s != true && s != 1 && s == sym, 'Symbol abstract equality does not ToNumber');
throws(() => String(s), 'TypeError', 'Symbol wrapper ToString');
throws(() => +s, 'TypeError', 'Symbol wrapper ToNumber');
throws(() => s + 1, 'TypeError', 'Symbol wrapper ToNumeric');
throws(() => symbolDesc.call(Object.create(Symbol.prototype)), 'TypeError', 'Symbol receiver brand');
throws(() => Symbol.prototype.valueOf.call(new Proxy(s, {})), 'TypeError', 'Proxy does not carry SymbolData');
check(JSON.stringify(s) === '{}', 'Symbol wrapper JSON');
check(JSON.stringify(Object.assign(Object(sym), { extra: 7 })) === '{"extra":7}', 'Symbol wrapper JSON expandos');
const hints = [];
Object.defineProperty(s, Symbol.toPrimitive, { configurable: true, value(hint) {
    check(this === s, 'Symbol toPrimitive receiver');
    hints.push(hint);
    return hint === 'string' ? '<&' : 1;
} });
check(Bun.escapeHTML(s) === '&lt;&amp;' && String(s) === '<&' && +s === 1 && s == true && hints.join() === 'string,string,number,default',
    'Symbol toPrimitive override and hints');
check(Symbol.prototype.valueOf.call(s) === sym && JSON.stringify(s) === '{}', 'SymbolData independent of coercion');
delete s[Symbol.toPrimitive];

for (const [primitive, ctor, tag] of cases) {
    const o = Object(primitive);
    let calls = 0;
    const parent = Object.create(ctor.prototype, { method: { get() {
        calls++;
        check(this === o, `${tag} inherited getter receiver`);
        return function () { return this.valueOf(); };
    } } });
    Object.setPrototypeOf(o, parent);
    check('method' in o && calls === 0 && o.method() === primitive && calls === 1, `${tag} inherited getter and property call`);
    Object.setPrototypeOf(o, null);
    check(!(o instanceof ctor) && !('method' in o) && o.valueOf === undefined, `${tag} changed prototype`);
    if (ctor !== BigInt && ctor !== Symbol) {
        throws(() => Bun.inspect(o), 'TypeError', `${tag} inspect without a prototype`, 'No default value');
    }
    const expectedTag = ctor === BigInt || ctor === Symbol ? 'Object' : tag;
    check(Object.prototype.toString.call(o) === `[object ${expectedTag}]` && ctor.prototype.valueOf.call(o) === primitive,
        `${tag} tag and slot after reparenting`);
    const descriptor = Object.getOwnPropertyDescriptor(ctor.prototype, Symbol.toStringTag);
    Object.defineProperty(ctor.prototype, Symbol.toStringTag, { configurable: true, get() { 'use strict'; return typeof this; } });
    check(Object.prototype.toString.call(primitive) === '[object object]', `${tag} ToObject before querying @@toStringTag`);
    if (descriptor) Object.defineProperty(ctor.prototype, Symbol.toStringTag, descriptor);
    else delete ctor.prototype[Symbol.toStringTag];
}

const n = Object(-0), str = Object('ok'), bool = Object(false);
check(Object.is(n.valueOf(), -0) && Object.is(+n, -0) && Object.is(structuredClone(n).valueOf(), -0), 'boxed negative zero');
check(str[0] === 'o' && str.length === 2 && 1 in str && !Reflect.deleteProperty(str, '0') && !Reflect.set(str, 'length', 0), 'String exotic properties');
check(Boolean(bool) && !Boolean.prototype.valueOf.call(bool) && bool + 2 === 2 && String(bool) === 'false', 'Boolean wrapper coercion');
check(JSON.stringify([Object(NaN), str, bool]) === '[null,"ok",false]', 'JSON boxed scalars');
check(JSON.stringify({ one: 1, 2: 2, 3: 3 }, [Object('one'), Object(2), Object(3n)]) === '{"one":1,"2":2}', 'JSON boxed replacer keys');
check(JSON.stringify({ x: 1 }, null, Object(2)) === '{\n  "x": 1\n}' && JSON.stringify({ x: 1 }, null, Object('z')) === '{\nz"x": 1\n}', 'JSON boxed space');
for (const [proto, primitive] of [[Number.prototype, 0], [String.prototype, ''], [Boolean.prototype, false]]) {
    check(types.isBoxedPrimitive(proto) && proto.valueOf() === primitive && JSON.stringify(proto) === JSON.stringify(primitive), 'built-in boxed prototype');
}
check(Object.getOwnPropertyDescriptor(String.prototype, 'length')?.value === 0, 'String.prototype length');
check(!types.isBoxedPrimitive(BigInt.prototype) && !types.isBoxedPrimitive(Symbol.prototype), 'unboxed BigInt and Symbol prototypes');
for (const ctor of [BigInt, Symbol]) {
    throws(() => structuredClone(ctor.prototype), 'DataCloneError', `${ctor.name} prototype clone`, 'The object can not be cloned.');
}
class BoxedNumber extends Number {}
const subclass = new BoxedNumber(3);
const plainNumber = structuredClone(subclass);
check(inspect(subclass) === '[Number (BoxedNumber): 3]' && Object.getPrototypeOf(plainNumber) === Number.prototype && plainNumber.valueOf() === 3,
    'wrapper subclass inspect and clone');

check(inspect(b) === '[BigInt: 12345n]' && inspect(s) === '[Symbol: Symbol(boxed)]', 'Node inspect BigInt and Symbol');
check(inspect(n) === '[Number: -0]' && inspect(str) === "[String: 'ok']" && inspect(bool) === '[Boolean: false]', 'Node inspect boxed scalars');
const shown = Object(1n);
shown.extra = 7;
shown[Symbol('key')] = 8;
Object.defineProperty(shown, 'valueOf', { value: () => 99 });
check(inspect(shown) === '[BigInt: 1n] { extra: 7, Symbol(key): 8 }', 'Node inspect slot and expandos');
const accessor = Object(1n);
let inspected = 0;
Object.defineProperty(accessor, '__test', { enumerable: true, get() { inspected++; return 7; } });
check(inspect(accessor) === '[BigInt: 1n] { __test: [Getter] }' && inspected === 0, 'Node inspect wrapper accessors');
check(inspect(accessor, { getters: true }) === '[BigInt: 1n] { __test: [Getter: 7] }' && inspected === 1, 'Node inspect calls getters on request');
check(Bun.inspect(n) === '[Number: 0]' && Bun.inspect(str) === '"ok"' && Bun.inspect(bool) === '[Boolean: false]', 'Bun inspect boxed scalars');
check(Bun.inspect(b) === 'BigInt {\n  toString: [Function: toString],\n  toLocaleString: [Function: toLocaleString],\n  valueOf: [Function: valueOf],\n}', 'Bun inspect BigInt');
check(Bun.inspect(s) === 'Symbol {\n  description: "boxed",\n  toString: [Function: toString],\n  valueOf: [Function: valueOf],\n  [Symbol(Symbol.toPrimitive)]: [Function: [Symbol.toPrimitive]],\n}', 'Bun inspect Symbol');
const displayed = Object(big);
displayed.first = 1;
displayed[Symbol('middle')] = 2;
displayed.last = 3;
check(Bun.inspect(displayed).includes('  first: 1,\n  [Symbol(middle)]: 2,\n  last: 3,\n'), 'Bun inspect wrapper insertion order');
console.log('primitive wrappers ok');
