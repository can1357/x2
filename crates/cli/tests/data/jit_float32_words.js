// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: float32 words ok

function check(ok, label) { if (!ok) throw new Error(label); }
const round = Math.fround;

// Read untrusted IEEE bits through the same numeric site after training it. A NaN
// with tag-like high bits must not be interpreted as a VM object reference.
const raw64 = new ArrayBuffer(24), data64 = new DataView(raw64), alias64 = new Float64Array(raw64);
data64.setBigUint64(8, 0xfffdffffffffffffn, true);
data64.setBigUint64(16, 0x7ff0000000000001n, true);
function loadAt(view, n) { return view[n]; }
function storeAt(view, n, x) { view[n] = x; }
for (let i = 0; i < 256; i++) {
    storeAt(alias64, 0, i - 100);
    check(loadAt(alias64, 0) === i - 100, 'signed integer to double');
}
check(Number.isNaN(loadAt(alias64, 1)) && Number.isNaN(loadAt(alias64, 2)), 'raw NaN words');
storeAt(alias64, 0, -0);
check(Object.is(loadAt(alias64, 0), -0), 'double signed zero');
storeAt(alias64, 0, Number.MIN_VALUE);
check(loadAt(alias64, 0) === Number.MIN_VALUE, 'double subnormal');
const buffer = new ArrayBuffer(40);
const view = new Float32Array(buffer, 4, 8);
const alias = new Float32Array(buffer, 4, 8);
const words = new Uint32Array(buffer, 4, 8);
const unit = 2 ** -149;
const input = new Float64Array([1 + 2 ** -24, 1 + 3 * 2 ** -24, -0, NaN,
                                unit, -unit / 2, 1.5 * unit, 2 ** 128]);
const expected = [1, 1 + 2 ** -22, -0, NaN, unit, -0, 2 * unit, Infinity];
const direct = new Float64Array(8), indexed = new Float64Array(8), method = new Float64Array(8);

function kernel(src, dst, other, direct, indexed, method) {
    for (let i = 0; i < 128; i++) {
        const k = i & 7, x = src[k];
        dst[k] = x;
        direct[k] = round(x);
        indexed[k] = other[k];
        method[k] = other.at(k - 8);
    }
}
kernel(input, view, alias, direct, indexed, method);
for (let k = 0; k < 8; ++k) {
    if (!Object.is(direct[k], expected[k])) throw new Error('fround ' + k);
    if (!Object.is(indexed[k], expected[k])) throw new Error('indexed ' + k);
    if (!Object.is(method[k], expected[k])) throw new Error('at ' + k);
}
// Arbitrary NaN payloads in aliased bytes must be Numbers, never tagged values.
function readBits(raw, floats) {
    for (let i = 0; i < 64; ++i) {
        raw[0] = i & 1 ? 0xff800123 : 0x7f800123;
        if (!Number.isNaN(floats[0]) || !Number.isNaN(floats.at(0))) return false;
        raw[0] = i & 1 ? 0x3f800000 : 0x80000000;
        if (!Object.is(floats[0], i & 1 ? 1 : -0)) return false;
    }
    return true;
}
check(readBits(words, alias), 'aliased raw words');

function access(v, x) {
    let last;
    for (let i = 0; i < 64; ++i) { v[0] = x; last = v[0]; }
    return last;
}
function at(v) {
    let last;
    for (let i = 0; i < 64; ++i) last = v.at(0);
    return last;
}
function atThrows(v) { try { at(v); } catch (e) { return e instanceof TypeError; } return false; }
const resizable = new ArrayBuffer(12, {maxByteLength: 24});
const fixed = new Float32Array(resizable, 4, 2);
check(access(fixed, 16777217) === 16777216 && at(fixed) === 16777216, 'live fixed view');
resizable.resize(8); // element 0's bytes still exist, but the entire fixed view is out of bounds.
check(access(fixed, 2) === undefined && atThrows(fixed), 'shrunk fixed view');
resizable.resize(12);
check(at(fixed) === 16777216 && access(fixed, 3) === 3, 'regrown view');
structuredClone(resizable, {transfer: [resizable]});
check(access(fixed, 4) === undefined && atThrows(fixed), 'detached view');

let calls = 0;
const coerced = { valueOf() { calls++; return 0.25; } };
check(access(alias, coerced) === 0.25 && calls === 64 && round(coerced) === 0.25 && calls === 65, 'coercion');
class FloatView extends Float32Array { at() { return 42; } }
const subclass = new FloatView(1);
check(access(subclass, 1 + 2 ** -24) === 1 && at(subclass) === 42, 'subclass method');
alias.at = () => 43;
check(at(alias) === 43 && alias[0] === 0.25, 'own method override');
if (typeof buffer.sliceToImmutable === 'function') {
    const readonly = new Float32Array(buffer.sliceToImmutable(), 4, 8);
    let threw = false;
    try { access(readonly, 5); } catch (e) { threw = e instanceof TypeError; }
    check(threw && at(readonly) === 0.25, 'readonly view');
}

function cancellation(a, b) {
    let sum = 0;
    for (let i = 0; i < 64; ++i) sum += round(a * b - 1);
    return sum;
}
// The binary64 product rounds to 1 before the subtraction; contracting would give -2^-54.
check(cancellation(1 + 2 ** -27, 1 - 2 ** -27) === 0, 'unfused product');
console.log('float32 words ok');
