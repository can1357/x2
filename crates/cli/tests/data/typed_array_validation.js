// RUN: --jit=off --baseline=off %s spec-copy-within
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s spec-copy-within
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s spec-copy-within
// STDOUT: typed array validation ok

const invalid = 'Underlying ArrayBuffer has been detached from the view or out-of-bounds';
const base = Object.getPrototypeOf(Uint8Array.prototype);
function equal(actual, expected, label) {
    if (!Object.is(actual, expected)) throw new Error(`${label}: got ${actual}, expected ${expected}`);
}
function throws(run, kind, label, message) {
    try { run(); } catch (e) {
        equal(e instanceof kind, true, `${label} error type (${e})`);
        if (message !== undefined) equal(e.message, message, `${label} error message`);
        return;
    }
    throw new Error(`${label}: did not throw`);
}

const argsFor = {
    at: (arg, cb) => [arg],
    copyWithin: (arg, cb) => [arg, arg, arg],
    entries: () => [],
    every: (arg, cb) => [cb],
    fill: (arg, cb) => [arg, arg, arg],
    filter: (arg, cb) => [cb],
    find: (arg, cb) => [cb],
    findIndex: (arg, cb) => [cb],
    findLast: (arg, cb) => [cb],
    findLastIndex: (arg, cb) => [cb],
    forEach: (arg, cb) => [cb],
    includes: (arg, cb) => [1, arg],
    indexOf: (arg, cb) => [1, arg],
    join: (arg, cb) => [arg],
    keys: () => [],
    lastIndexOf: (arg, cb) => [1, arg],
    map: (arg, cb) => [cb],
    reduce: (arg, cb) => [cb],
    reduceRight: (arg, cb) => [cb],
    reverse: () => [],
    set: (arg, cb) => [arg, arg],
    slice: (arg, cb) => [arg, arg],
    some: (arg, cb) => [cb],
    sort: (arg, cb) => [cb],
    subarray: (arg, cb) => [arg, arg],
    toLocaleString: (arg, cb) => [arg, arg],
    toReversed: () => [],
    toSorted: (arg, cb) => [cb],
    toString: () => [],
    values: () => [],
    with: (arg, cb) => [arg, arg],
    [Symbol.iterator]: () => [],
};

// A plain Array and every typed kind share one function, not merely one implementation.
equal(Uint8Array.prototype.toString, Array.prototype.toString, 'toString alias');
equal(base.values, base[Symbol.iterator], 'iterator alias');
equal(Array.prototype.toString.call({ join() { return this.value; }, value: 17 }), 17, 'generic toString');
equal(Array.prototype.toString.call({0: 'a', 1: 'b', length: 2, join: Array.prototype.join}), 'a,b', 'borrowed join');
try {
    Object.defineProperty(Number.prototype, 'join', { configurable: true, get() {
        'use strict';
        const receiver = this;
        return function () {
            'use strict';
            equal(this, receiver, 'borrowed toString keeps the boxed receiver');
            equal(this instanceof Number, true, 'borrowed toString boxes a number');
            return this.valueOf();
        };
    } });
    equal(base.toString.call(17), 17, 'borrowed toString on primitive');
} finally {
    delete Number.prototype.join;
}

for (const state of ['detached', 'out of bounds', 'tracking out of bounds']) {
    const buffer = new ArrayBuffer(8, { maxByteLength: 16 });
    const array = state === 'tracking out of bounds' ? new Uint8Array(buffer, 4) : new Uint8Array(buffer, 4, 3);
    if (state === 'detached') buffer.transfer(); else buffer.resize(2);
    for (const [k, expected] of [['length', 0], ['byteLength', 0], ['byteOffset', 0], ['buffer', buffer], [Symbol.toStringTag, 'Uint8Array']]) {
        equal(array[k], expected, `${state} ${String(k)}`);
    }
    const tag = Object.getOwnPropertyDescriptor(base, Symbol.toStringTag).get;
    equal(tag.call({}), undefined, 'tag of unbranded receiver');
    equal(tag.call(array), 'Uint8Array', 'tag of invalid view');
    equal(array[0], undefined, `${state} indexed read`);
    const events = [];
    const arg = {
        toString() { events.push('text'); return '|'; },
        valueOf() { events.push('number'); return 0; },
        get length() { events.push('length'); return 0; },
    };
    const callback = () => { events.push('callback'); return 1; };
    for (const key of Reflect.ownKeys(argsFor)) {
        const label = `${state} ${String(key)}`;
        const args = argsFor[key](arg, callback);
        const subarray = key === 'subarray'; // It uses length zero, then constructs a new view.
        throws(() => Reflect.apply(base[key], array, args), subarray && state !== 'detached' ? RangeError : TypeError,
            label, subarray ? undefined : invalid);
        equal(events.join(','), subarray ? 'number,number' : key === 'set' ? 'number' : '', `${label} argument effects`);
        events.length = 0;
    }
    throws(() => array.set(arg, { valueOf() { events.push('offset'); return -1; } }), RangeError, 'negative set offset precedes validation');
    equal(events.join(','), 'offset', 'negative offset coercion ran once');
    for (const method of ['sort', 'toSorted']) {
        throws(() => array[method](arg), TypeError, `${method} comparator precedes validation`,
            `TypedArray.prototype.${method} requires the comparator argument to be a function or undefined`);
    }
    throws(() => String(array), TypeError, 'String', invalid);
    throws(() => `${array}`, TypeError, 'template literal', invalid);
    throws(() => Bun.stripANSI(array), TypeError, 'stripANSI', invalid);
    throws(() => Bun.stringWidth(array), TypeError, 'stringWidth', invalid);
    Object.defineProperty(array, 'join', { configurable: true, get() {
        equal(this, array, 'join getter receiver');
        return function (...args) {
            equal(this, array, 'join function receiver');
            equal(args.length, 0, 'toString passes no arguments to join');
            return 42;
        };
    } });
    equal(array.toString('ignored'), 42, 'toString dispatches to own join before validation');
    equal(String(array), '42', 'String uses custom join');
    Object.defineProperty(array, 'join', { value: null });
    equal(array.toString(), '[object Uint8Array]', 'noncallable join uses Object toString');
}

// Unlike slice, subarray can use the original offset to construct a valid empty view.
{
    const b = new ArrayBuffer(8, { maxByteLength: 16 }), a = new Uint8Array(b, 1, 6);
    b.resize(4);
    equal(a.byteOffset, 0, 'out-of-bounds offset getter');
    const sub = a.subarray();
    equal(sub.buffer, b, 'subarray retains the original buffer');
    equal(sub.byteOffset, 1, 'subarray uses internal offset');
    equal(sub.length, 0, 'subarray from an out-of-bounds source is empty');
    const empty = new Uint8Array(b, 4, 0);
    equal(empty.byteOffset, 4, 'zero-length view at the end stays in bounds');
    equal(empty.toString(), '', 'in-bounds empty view stringifies');
}

// The entry length is snapshotted, but each element is read after the separator conversion.
const buffer = new ArrayBuffer(6, { maxByteLength: 12 });
const tracking = new Uint8Array(buffer, 1);
tracking.set([1, 2, 3, 4, 5]);
equal(tracking.join({toString() { buffer.resize(3); return '\ud800'; }}), '1\ud8002\ud800\ud800\ud800', 'join with shrink and lone-surrogate separator');
let count = 0;
equal(new Uint8Array(0).join({toString() { count++; return '-'; }}), '', 'join live empty view');
equal(count, 1, 'live empty join still coerces separator');

// Locale methods are looked up on each live element and called with the primitive receiver.
equal(new Uint16Array([1000, 12345]).toLocaleString('en-US'), '1,000,12,345', 'locale formatting differs from join');
const oldNumber = Number.prototype.toLocaleString;
const oldBigInt = BigInt.prototype.toLocaleString;
try {
    const options = {};
    Number.prototype.toLocaleString = function (locales, received) {
        'use strict';
        equal(arguments.length, 2, 'locale argument count');
        equal(locales, 'test-locales', 'locale parameter');
        equal(received, options, 'options parameter');
        equal(this, 1, 'first number');
        Number.prototype.toLocaleString = function () {
            'use strict';
            equal(this, 2, 'second number');
            buffer.resize(2);
            return {toString() { return '\ud800'; }};
        };
        return 10;
    };
    buffer.resize(5);
    equal(tracking.toLocaleString('test-locales', options, 'ignored'), '10,\ud800,,', 'locale reads after each call');
    BigInt.prototype.toLocaleString = function (locales, options) {
        'use strict';
        equal(typeof this, 'bigint', 'BigInt receiver type');
        equal(arguments.length, 2, 'omitted locale arguments are passed explicitly');
        equal(locales, undefined, 'omitted locale');
        equal(options, undefined, 'omitted options');
        return this + 1n;
    };
    equal(new BigInt64Array([2n, -5n]).toLocaleString(), '3,-4', 'BigInt locale strings');
    Number.prototype.toLocaleString = null;
    throws(() => new Uint8Array(1).toLocaleString(), TypeError, 'noncallable element locale method');
} finally {
    Number.prototype.toLocaleString = oldNumber;
    BigInt.prototype.toLocaleString = oldBigInt;
}

// Warm the same operation sites on a valid view before invalidating it.
function at(a) { return a.at(0); }
function includes(a) { return a.includes(1, 0); }
function indexOf(a) { return a.indexOf(1, 0); }
function lastIndexOf(a) { return a.lastIndexOf(1, 0); }
function copy(a) { return a.copyWithin(0, 0, 1); }
function set(a, source) { return a.set(source, 0); }
function fill(a) { return a.fill(1, 0, 1); }
function metadata(a) { return a.length + a.byteLength + a.byteOffset; }
for (const detach of [false, true]) {
    const b = new ArrayBuffer(6, { maxByteLength: 8 });
    const a = new Uint8Array(b, 2, 2), source = new Uint8Array([1]);
    const iterator = a.values();
    for (let i = 0; i < 80; i++) {
        equal(metadata(a), 6, 'warm metadata');
        equal(fill(a), a, 'warm fill');
        equal(at(a), 1, 'warm at');
        equal(includes(a), true, 'warm includes');
        equal(indexOf(a), 0, 'warm indexOf');
        equal(lastIndexOf(a), 0, 'warm lastIndexOf');
        equal(copy(a), a, 'warm copyWithin');
        equal(set(a, source), undefined, 'warm set');
    }
    if (detach) b.transfer(); else b.resize(1);
    equal(metadata(a), 0, 'warmed invalid metadata');
    for (const method of [at, includes, indexOf, lastIndexOf, copy, fill, a => set(a, source), () => iterator.next()]) {
        throws(() => method(a), TypeError, 'warmed invalid view', invalid);
    }
    throws(() => set(source, a), TypeError, 'warmed set with invalid source', invalid);
    if (!detach) {
        b.resize(6);
        equal(metadata(a), 6, 'warmed metadata recovers after regrowth');
        equal(iterator.next().value, 0, 'iterator can continue after regrowth');
    }
}

// A fixed view can become invalid in argument coercion. Reads and writes handle it differently.
for (const [method, expected] of [
    [(a, x) => a.at(x), undefined], [(a, x) => a.includes(undefined, x), true],
    [(a, x) => a.indexOf(undefined, x), -1], [(a, x) => a.lastIndexOf(undefined, x), -1],
    [(a, x) => a.fill(x), TypeError], [(a, x) => a.copyWithin(x, 1), TypeError],
    [(a, x) => a.set([1], x), TypeError], [(a, x) => a.with(x, 1), RangeError],
]) {
    const b = new ArrayBuffer(6, { maxByteLength: 8 }), a = new Uint8Array(b, 2, 2);
    const arg = { valueOf() { b.resize(1); return 0; } };
    if (typeof expected === 'function') throws(() => method(a, arg), expected, 'coercion made view invalid');
    else equal(method(a, arg), expected, 'read after coercion made view invalid');
}
// ECMA-262 revalidates copyWithin after coercion only for a nonempty copy. Bun 1.4.5
// also throws for a zero-count copy; exercise the spec path in x2's fixture runs.
if (process.argv.includes('spec-copy-within')) {
    const b = new ArrayBuffer(6, { maxByteLength: 8 }), a = new Uint8Array(b, 2, 2);
    equal(a.copyWithin({ valueOf() { b.resize(1); return 0; } }, 1, 1), a, 'zero-count copy does not revalidate');
}
for (const C of [Float32Array, BigInt64Array]) {
    const b = new ArrayBuffer(24, { maxByteLength: 32 }), a = new C(b);
    const arg = { valueOf() { b.resize(8); return C === Float32Array ? 7 : 7n; } };
    if (C === Float32Array) {
        const result = a.with(0, arg);
        equal(result[0], 7, 'with shrunk float replacement');
        equal(result[1], 0, 'with retains in-bounds float');
        equal(result[2], NaN, 'with converts missing float to NaN');
    } else {
        throws(() => a.with(0, arg), TypeError, 'with cannot convert missing element to BigInt');
    }
}
console.log('typed array validation ok');
