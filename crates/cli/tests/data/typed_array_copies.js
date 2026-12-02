// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

function check(ok, label) { if (!ok) throw new Error(label); }
function equal(actual, expected, label) {
    check(actual.length === expected.length, `${label}: length ${actual.length} != ${expected.length}`);
    for (let i = 0; i < expected.length; i++) {
        check(Object.is(actual[i], expected[i]), `${label}: at ${i}, ${actual[i]} != ${expected[i]}`);
    }
}
function throws(f, ErrorKind, label) {
    try { f(); } catch (e) { check(e instanceof ErrorKind, `${label}: ${e}`); return; }
    throw new Error(`${label}: did not throw`);
}

const kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array,
               Int32Array, Uint32Array, Float16Array, Float32Array, Float64Array,
               BigInt64Array, BigUint64Array];
const numbers = [-0, 0.5, 1.5, 2.5, -127.75, 255.5, -1, 257, 4294967295, 4294967296,
                 1e30, 5e-324, Infinity, -Infinity, NaN, 13.75, -65505, 70000, 23];
const bigints = [0n, -1n, 2n ** 63n - 1n, 2n ** 63n, 2n ** 64n, -(2n ** 85n) - 7n];
const big = K => K === BigInt64Array || K === BigUint64Array;

function set(target, source, offset) { return target.set(source, offset); }
function copyPair(S, T, direction) {
    const common = direction !== 0 ? new ArrayBuffer(256) : null;
    const source = common ? new S(common, direction > 0 ? 0 : 8, 19) : new S(19);
    const target = common ? new T(common, direction > 0 ? 8 : 0, 29) : new T(29);
    const data = big(S) ? bigints : numbers;
    for (let pass = 0; pass < 8; pass++) {
        for (let i = 0; i < source.length; i++) source[i] = data[(i + pass) % data.length];
        const want = new T(target.length);
        for (let i = 0; i < target.length; i++) want[i] = target[i];
        if (big(S) !== big(T)) {
            throws(() => set(target, source, 1), TypeError, `${S.name} → ${T.name}`);
        } else {
            // Take all source values before writing any target element: cross-kind writes
            // can otherwise trample source bytes of a different width in either direction.
            for (let i = 0; i < source.length; i++) want[i + 1] = source[i];
            check(set(target, source, 1) === undefined, 'set result');
        }
        equal(target, want, `${S.name} → ${T.name}, direction ${direction}`);
    }
}
for (const S of kinds) for (const T of kinds) for (const direction of [0, -1, 1]) copyPair(S, T, direction);

function dense(target, source) { return target.set(source); }
for (const K of kinds) {
    const source = big(K) ? bigints : numbers;
    const target = new K(source.length + 2), want = new K(target.length);
    for (let i = 0; i < source.length; i++) want[i] = source[i];
    for (let pass = 0; pass < 12; pass++) {
        check(dense(target, source) === undefined, 'dense set result');
        equal(target, want, `dense ${K.name}`);
    }
}
const target = new Uint8Array(4);
const denseSource = [21, 22, 23, 24];
for (let i = 0; i < 15; i++) dense(target, denseSource);
let observed = 0;
Object.defineProperty(denseSource, '1', { get() { observed++; check(target[0] === 31, 'coercive fallback write order'); return 42; } });
denseSource[0] = 31;
dense(target, denseSource);
equal(target, [31, 42, 23, 24], 'accessor source after recording');
check(observed === 1, 'source getter ran exactly once');
throws(() => set(target, new Uint8Array(3), 2), RangeError, 'typed source too long');
throws(() => set(target, [1], -1), RangeError, 'negative offset');
const coerced = { valueOf() { observed++; return -0; } };
set(target, [-0, NaN, 43], coerced);
equal(target, [0, 0, 43, 24], 'non-integral and coercive fallback');
check(observed === 2, 'offset coerced once');

function rel(i, n) { return i < 0 ? Math.max(0, n + i) : Math.min(i, n); }
function within(a, to, start, end) { return a.copyWithin(to, start, end); }
function slice(a, start, end) { return a.slice(start, end); }
function subarray(a, start, end) { return a.subarray(start, end); }
const windows = [[-20, 20], [-4, -1], [1, 5], [5, 1], [0, 0], [3, 10], [0, undefined]];
for (const K of kinds) {
    const a = new K(9);
    const toValue = big(K) ? n => BigInt(n) : n => n;
    for (let pass = 0; pass < 14; pass++) {
        for (const [to, start, end] of [[2, 0, 7], [0, 2, 9], [-4, -9, -1], [20, 0, 9], [1, 2, undefined]]) {
            const want = [];
            for (let i = 0; i < a.length; i++) a[i] = want[i] = toValue(i + pass);
            const from = rel(start, a.length), until = end === undefined ? a.length : rel(end, a.length);
            const dst = rel(to, a.length), count = Math.max(0, Math.min(until - from, a.length - dst));
            for (let j = 0; j < count; j++) want[dst + j] = a[from + j];
            check(within(a, to, start, end) === a, 'copyWithin returns receiver');
            equal(a, want, `${K.name} copyWithin`);
        }
        for (const [start, end] of windows) {
            const first = rel(start, a.length), last = end === undefined ? a.length : rel(end, a.length);
            const expected = [];
            for (let j = first; j < last; j++) expected.push(a[j]);
            const c = slice(a, start, end), v = subarray(a, start, end);
            equal(c, expected, `${K.name} slice`);
            equal(v, expected, `${K.name} subarray`);
            check(c.buffer !== a.buffer && v.buffer === a.buffer, 'copy versus shared view');
            if (v.length) {
                v[0] = toValue(100);
                check(a[first] === toValue(100) && Object.is(c[0], expected[0]), 'shared mutation');
            }
        }
    }
}

// An exact copy must preserve element bits, including non-canonical NaNs.
const raw = new ArrayBuffer(16);
const bits = new BigUint64Array(raw);
bits[0] = 0x7ff0000000000001n;
const floats = new Float64Array(raw);
for (let pass = 0; pass < 20; pass++) {
    floats.set(new Float64Array(raw, 0, 1), 1);
    check(bits[1] === bits[0], 'set NaN bits');
    check(new BigUint64Array(slice(floats, 0, 1).buffer)[0] === bits[0], 'slice NaN bits');
}

function allocationLoop(a, mode) {
    let last;
    for (let i = 0; i < 12; i++) last = mode ? a.subarray(0, 2) : a.slice(0, 2);
    return last;
}
const plain = new Uint8Array([19, 255, 3, 4]);
for (let i = 0; i < 15; i++) {
    check(allocationLoop(plain, false) instanceof Uint8Array, 'warm slice species');
    check(allocationLoop(plain, true) instanceof Uint8Array, 'warm subarray species');
}
let speciesHits = 0;
Object.defineProperty(Uint8Array, Symbol.species, { configurable: true, get() { speciesHits++; return Int16Array; } });
let result = allocationLoop(plain, false);
check(result instanceof Int16Array, 'concrete constructor species invalidates the trace');
equal(result, [19, 255], 'conversion to wider species');
result = allocationLoop(plain, true);
check(result instanceof Int16Array && result.buffer === plain.buffer, 'alternate subarray kind shares bytes');
check(speciesHits === 24, 'one species lookup per invocation');
delete Uint8Array[Symbol.species];
const TypedArray = Object.getPrototypeOf(Uint8Array);
const species = Object.getOwnPropertyDescriptor(TypedArray, Symbol.species);
Object.defineProperty(TypedArray, Symbol.species, { configurable: true, get() { return Int16Array; } });
check(allocationLoop(plain, false) instanceof Int16Array, 'base species guard');
Object.defineProperty(TypedArray, Symbol.species, species);
const proto = Uint8Array.prototype, constructor = proto.constructor;
proto.constructor = { [Symbol.species]: Int16Array };
check(allocationLoop(plain, false) instanceof Int16Array, 'live constructor slot guard');
proto.constructor = constructor;
Object.defineProperty(plain, 'constructor', { configurable: true, get() { speciesHits++; return { [Symbol.species]: Uint8ClampedArray }; } });
check(allocationLoop(plain, false) instanceof Uint8ClampedArray, 'own accessor constructor');
check(speciesHits === 36, 'constructor getter runs once');
delete plain.constructor;
const alternate = {slice: proto.slice, subarray: proto.subarray, constructor: { [Symbol.species]: Int8Array }};
Object.setPrototypeOf(plain, alternate);
equal(allocationLoop(plain, false), [19, -1], 'instance prototype override');
Object.setPrototypeOf(plain, proto);

class Subclass extends Uint8Array {}
class Wide extends Uint8Array { static get [Symbol.species]() { return Int16Array; } }
check(allocationLoop(new Subclass([5, 9]), false) instanceof Subclass, 'inherited subclass species');
const wide = new Wide([21, 250, 3, 4]);
equal(allocationLoop(wide, false), [21, 250], 'subclass custom species copy');
check(allocationLoop(wide, true) instanceof Int16Array, 'subclass custom species view');
throws(() => wide.subarray(1, 2), RangeError, 'alternate kind alignment');
plain.constructor = { [Symbol.species]: () => null };
throws(() => plain.slice(0, 0), TypeError, 'species must be constructable even for an empty slice');
plain.constructor = { [Symbol.species]: function () { return new Uint8Array(1); } };
throws(() => plain.slice(0, 2), TypeError, 'slice species must be long enough');
plain.constructor = { [Symbol.species]: function () { return new BigInt64Array(2); } };
throws(() => plain.subarray(0, 2), TypeError, 'subarray species content type');
const alias = new Uint8Array([11, 22, 33, 44, 55, 66]);
const overlappingResult = alias.subarray(2, 6);
alias.constructor = { [Symbol.species]: function () { return overlappingResult; } };
equal(alias.slice(0, 4), [11, 22, 11, 22], 'custom species copies in forward order when the result aliases');

function liveLoop(a, source) {
    let sum = 0;
    for (let i = 0; i < 12; i++) {
        a.set(source, 0);
        a.copyWithin(1, 0, 1);
        sum += a.slice(0, 2).length + a.subarray(0, 2).length;
    }
    return sum;
}
const resizable = new ArrayBuffer(16, {maxByteLength: 32});
const fixed = new Uint8Array(resizable, 8, 8);
const source = new Uint8Array([7, 9]);
for (let i = 0; i < 12; i++) check(liveLoop(fixed, source) === 48, 'warm fixed view');
resizable.resize(4);
throws(() => liveLoop(fixed, source), TypeError, 'shrunk target');
throws(() => within(fixed, 1, 0, 1), TypeError, 'shrunk copyWithin');
throws(() => slice(fixed, 0, 1), TypeError, 'shrunk slice');
throws(() => subarray(fixed, 0, 1), RangeError, 'shrunk subarray starts past end of the buffer');
resizable.resize(16);
check(liveLoop(fixed, source) === 48, 'fixed view restored after growth');
const tracking = new Uint8Array(resizable, 4);
let tail, stopped;
for (let i = 0; i < 15; i++) {
    tail = subarray(tracking, -9, undefined);
    stopped = subarray(tracking, -9, 10);
    check(liveLoop(tracking, source) === 48, 'tracking source span');
}
resizable.resize(24);
check(tail.length === 17 && stopped.length === 7, 'omitted or undefined end tracks, explicit end is fixed');
check(subarray(tracking, -9, undefined).length === 9, 'negative bound uses grown length');
resizable.transfer();
throws(() => liveLoop(tracking, source), TypeError, 'detached target');
const emptyBuffer = new ArrayBuffer(0), empty = new Uint8Array(emptyBuffer), nothing = new Uint8Array(0);
for (let i = 0; i < 12; i++) check(liveLoop(empty, nothing) === 0, 'warm empty view');
emptyBuffer.transfer();
throws(() => liveLoop(empty, nothing), TypeError, 'empty detached target');
throws(() => set(target, empty, 0), TypeError, 'empty detached source');
throws(() => within(empty, 1, 0, 1), TypeError, 'empty detached move');
throws(() => slice(empty, 0, 1), TypeError, 'empty detached slice');
throws(() => subarray(empty, 0, 1), TypeError, 'empty detached subarray');

// STDOUT: typed array copies ok
console.log('typed array copies ok');
