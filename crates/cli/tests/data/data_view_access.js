// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

function check(ok, message) { if (!ok) throw new Error(message); }
function throws(f, ErrorType, message) {
    try { f(); } catch (e) {
        check(e instanceof ErrorType && e.message === message && e.code === undefined,
              `wanted ${ErrorType.name}: ${message}; got ${e.name}: ${e.message}`);
        return;
    }
    throw new Error(`expected ${ErrorType.name}: ${message}`);
}

// Read from a different window so the getter sees bytes, not its own setter's SSA value.
function int8(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setInt8(at, x, le); y = v.getInt8(at + 12, le); }
    return y;
}
function uint8(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setUint8(at, x, le); y = v.getUint8(at + 12, le); }
    return y;
}
function int16(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setInt16(at, x, le); y = v.getInt16(at + 12, le); }
    return y;
}
function uint16(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setUint16(at, x, le); y = v.getUint16(at + 12, le); }
    return y;
}
function int32(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setInt32(at, x, le); y = v.getInt32(at + 12, le); }
    return y;
}
function uint32(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setUint32(at, x, le); y = v.getUint32(at + 12, le); }
    return y;
}
function float16(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setFloat16(at, x, le); y = v.getFloat16(at + 12, le); }
    return y;
}
function float32(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setFloat32(at, x, le); y = v.getFloat32(at + 12, le); }
    return y;
}
function float64(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setFloat64(at, x, le); y = v.getFloat64(at + 12, le); }
    return y;
}
function bigInt64(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setBigInt64(at, x, le); y = v.getBigInt64(at + 12, le); }
    return y;
}
function bigUint64(v, at, x, le) {
    let y;
    for (let i = 0; i < 12; i++) { v.setBigUint64(at, x, le); y = v.getBigUint64(at + 12, le); }
    return y;
}

const kinds = [
    ['Int8', int8, 1, [[257, 1, 0x01n], [255, -1, 0xffn], [-257, -1, 0xffn], [NaN, 0, 0n]]],
    ['Uint8', uint8, 1, [[-1, 255, 0xffn], [258, 2, 0x02n], [-0, 0, 0n], [-1.25, 255, 0xffn]]],
    ['Int16', int16, 2, [[0x180fe, -32514, 0x80fen], [-1, -1, 0xffffn], [NaN, 0, 0n]]],
    ['Uint16', uint16, 2, [[0x180fe, 33022, 0x80fen], [-2, 65534, 0xfffen], [Infinity, 0, 0n]]],
    ['Int32', int32, 4, [[0x180fe2102, -2130829054, 0x80fe2102n], [-1, -1, 0xffffffffn], [-0, 0, 0n]]],
    ['Uint32', uint32, 4, [[0x80fe2102, 0x80fe2102, 0x80fe2102n], [-1, 0xffffffff, 0xffffffffn],
        [4294967297.75, 1, 1n], [-4294967297.75, 0xffffffff, 0xffffffffn],
        [2 ** 64 + 4096, 4096, 0x1000n], [-(2 ** 64 + 4096), 0xfffff000, 0xfffff000n],
        [2 ** 86, 0, 0n], [-Infinity, 0, 0n], [NaN, 0, 0n]]],
    ['Float16', float16, 2, [[257, 257, 0x5c04n], [1.5, 1.5, 0x3e00n], [1 + 1 / 2048, 1, 0x3c00n],
        [1 + 3 / 2048, 1.001953125, 0x3c02n], [2 ** -24, 2 ** -24, 1n],
        [-(2 ** -26), -0, 0x8000n], [65520, Infinity, 0x7c00n]]],
    ['Float32', float32, 4, [[16777217, 16777216, 0x4b80_0000n],
        [0.1, 0.10000000149011612, 0x3dcc_cccdn], [-0, -0, 0x8000_0000n],
        [-(2 ** -149), -(2 ** -149), 0x8000_0001n], [2 ** 128, Infinity, 0x7f80_0000n]]],
    ['Float64', float64, 8, [[42, 42, 0x4045_0000_0000_0000n],
        [0.1, 0.1, 0x3fb9_9999_9999_999an], [-0, -0, 0x8000_0000_0000_0000n],
        [-(2 ** -1074), -(2 ** -1074), 0x8000_0000_0000_0001n]]],
    ['BigInt64', bigInt64, 8, [[0x80fe2102n, 0x80fe2102n, 0x80fe2102n],
        [0x8000_0000_0000_0001n, -0x7fff_ffff_ffff_ffffn, 0x8000_0000_0000_0001n],
        [-(2n ** 100n) - 0x10203040n, -0x10203040n, 0xffff_ffff_efdf_cfc0n]]],
    ['BigUint64', bigUint64, 8, [[-1n, 0xffff_ffff_ffff_ffffn, 0xffff_ffff_ffff_ffffn],
        [2n ** 100n + 0xff00_ff00_f001_0100n, 0xff00_ff00_f001_0100n, 0xff00_ff00_f001_0100n]]],
];

// The subclass takes the native path even though it inherits the very same methods.
class NativeView extends DataView {}
const spanStart = 2, spanLength = 21, at = 1;
const buffer = new ArrayBuffer(32), nativeBuffer = new ArrayBuffer(32);
const exact = new DataView(buffer, spanStart, spanLength);
const native = new NativeView(nativeBuffer, spanStart, spanLength);
const bytes = new Uint8Array(buffer), nativeBytes = new Uint8Array(nativeBuffer);
for (const [kind, run, width, vectors] of kinds) {
    const get = 'get' + kind, set = 'set' + kind;
    for (const [key, length] of [[get, 1], [set, 2]]) {
        const descriptor = Object.getOwnPropertyDescriptor(DataView.prototype, key);
        const f = descriptor.value;
        check(f.name === key && f.length === length && descriptor.writable
              && !descriptor.enumerable && descriptor.configurable, `${key} descriptor`);
    }
    for (const [value, expected, bits] of vectors) {
        for (const le of [false, true]) {
            bytes.fill(0x5a);
            nativeBytes.fill(0x5a);
            const pattern = [];
            for (let i = 0; i < width; i++) {
                pattern[i] = Number((bits >> BigInt((le ? i : width - 1 - i) * 8)) & 255n);
                bytes[spanStart + at + 12 + i] = pattern[i];
                nativeBytes[spanStart + at + 12 + i] = pattern[i];
            }
            check(native[set](at, value, le) === undefined, `${kind} native setter result`);
            const nativeGot = native[get](at + 12, le);
            const got = run(exact, at, value, le);
            check(Object.is(got, expected) && Object.is(got, nativeGot), `${kind} ${value} ${le} read: ${got}`);
            for (let i = 0; i < width; i++) {
                const byte = spanStart + at + i;
                check(bytes[byte] === pattern[i] && bytes[byte] === nativeBytes[byte], `${kind} ${value} ${le} byte ${i}`);
            }
            check(bytes[spanStart + at - 1] === 0x5a && bytes[spanStart + at + width] === 0x5a,
                  `${kind} store stays in its byte window`);
        }
    }
}

function alternates(v) {
    let sum = 0;
    for (let i = 0; i < 32; i++) sum += v.getUint16(1, (i & 1) === 0);
    return sum;
}
exact.setUint16(at, 0x1234);
check(exact.getUint16(at, false) === 0x1234 && exact.getUint16(at, true) === 0x3412, 'default is big endian');
check(alternates(exact) === 16 * (0x1234 + 0x3412), 'boolean endianness changes inside a trace');

function copyDoubles(v, input) {
    for (let i = 0; i < 32; i++) v.setFloat64(1, input.getFloat64(1));
    return v.getFloat64(1);
}
const rawFloat = new DataView(new ArrayBuffer(16));
rawFloat.setBigUint64(1, 0x7ff0_0123_4567_89abn);
check(Number.isNaN(copyDoubles(exact, rawFloat)), 'big-endian signaling NaN stays a Number');
check(Number.isNaN(exact.getFloat64(1)), 'big-endian setter writes a NaN');

const out = 'Out of bounds access';
const invalid = 'Underlying ArrayBuffer has been detached from the view or out-of-bounds';
function read16(v, index) {
    let n = 0;
    for (let i = 0; i < 16; i++) n += v.getUint16(index);
    return n;
}
function write16(v, index) { for (let i = 0; i < 16; i++) v.setUint16(index, 0xcafe); }
write16(exact, spanLength - 2);
check(read16(exact, spanLength - 2) === 16 * 0xcafe, 'last full word');
throws(() => read16(exact, spanLength - 1), RangeError, out);
throws(() => write16(exact, spanLength - 1), RangeError, out);
throws(() => read16(exact, -1), RangeError, 'byteOffset cannot be negative');
throws(() => write16(exact, 2 ** 53), RangeError, 'byteOffset larger than (2 ** 53) - 1');
throws(() => DataView.prototype.getUint16.call({}), TypeError, 'Receiver of DataView method must be a DataView');
check(exact.getUint16(-0.9) === exact.getUint16(0), 'offset truncates before sign check');
throws(() => exact.setBigInt64(0, 1), TypeError, 'Invalid argument type in ToBigInt operation');
throws(() => exact.setBigUint64(0, 'not a number'), SyntaxError, 'Failed to parse String to BigInt');
exact.setBigUint64(0, true);
check(exact.getBigUint64(0) === 1n, 'native ToBigInt converts booleans');

buffer.transfer();
throws(() => read16(exact, at), TypeError, invalid);
throws(() => write16(exact, at), TypeError, invalid);
throws(() => read16(exact, -1), RangeError, 'byteOffset cannot be negative');

const rab = new ArrayBuffer(16, {maxByteLength: 32});
const fixed = new DataView(rab, 3, 10), tracking = new DataView(rab, 3);
write16(fixed, 1);
check(read16(fixed, 1) === 16 * 0xcafe && read16(tracking, 1) === 16 * 0xcafe, 'initial fixed and tracking');
rab.resize(6);
throws(() => read16(fixed, 1), TypeError, invalid);
throws(() => write16(fixed, 1), TypeError, invalid);
check(read16(tracking, 1) === 16 * 0xcafe, 'tracking view still covers the word');
throws(() => read16(tracking, 2), RangeError, out);
let order = '';
const index = {valueOf() { order += 'i'; return 1.9; }};
const value = {valueOf() { order += 'v'; return 0x1234; }};
const endian = {valueOf() { order += 'e'; return false; }};
throws(() => fixed.setUint16(index, value, endian), TypeError, invalid);
check(order === 'iv', 'offset and value coerce before checking the backing; truthiness does not call valueOf');
rab.resize(20);
write16(fixed, 1);
check(read16(fixed, 1) === 16 * 0xcafe && tracking.byteLength === 17, 'fixed view revives after growth');
fixed.setUint16(index, value, endian);
check(fixed.getUint16(1, true) === 0x1234 && order === 'iviv', 'truthy endian operand uses little endian');

function dispatch(v) {
    let n = 0;
    for (let i = 0; i < 16; i++) n += v.getUint16(0);
    return n;
}
const shadowed = new DataView(new ArrayBuffer(4));
shadowed.setUint16(0, 7);
check(dispatch(shadowed) === 16 * 7, 'warm the original accessor');
shadowed.getUint16 = function () { return 11; };
check(dispatch(shadowed) === 16 * 11, 'own method shadows the builtin');
delete shadowed.getUint16;
check(dispatch(shadowed) === 16 * 7, 'remove own method');
Object.setPrototypeOf(shadowed, {getUint16() { return 13; }});
check(dispatch(shadowed) === 16 * 13, 'instance prototype overrides the builtin');
const fresh = new DataView(new ArrayBuffer(4));
fresh.setUint16(0, 17);
check(dispatch(fresh) === 16 * 17, 'warm a new exact view');
const builtin = DataView.prototype.getUint16;
DataView.prototype.getUint16 = function () { return 19; };
check(dispatch(fresh) === 16 * 19, 'prototype method replacement invalidates the trace');
DataView.prototype.getUint16 = builtin;

// STDOUT: data view access ok
console.log('data view access ok');
