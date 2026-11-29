// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --jit-stress %s
// STDOUT: arith 944f5f38
// STDOUT: chains d8747a2d
// STDOUT: nan signs 7b2b2e35
// STDOUT: stale load 1.5 -2.5 3.5 4.5 -1 -2 -3 -4
// STDOUT: in place 0 -4 -3.5 -4.25 -4 -4 -4 -4
// STDOUT: f32 ok

// `Math.fround` of `+ - * /` and `Math.sqrt` on `Float32Array` elements (and exact
// constants) is single-precision arithmetic in traces: every result must keep the bits of
// the double computation rounded to binary32, signed zeros, infinities, subnormals and
// overflow included. NaN results are compared by sign only where one operand is a NaN.

function check(ok, label) { if (!ok) throw new Error(label); }

const BITS = [
    0x00000000, 0x80000000, 0x00000001, 0x807fffff, 0x00800000, 0x3f800000, 0xbf800000,
    0x3f800001, 0x7f7fffff, 0xff7fffff, 0x5f800000, 0x1f800000, 0x4b800000, 0x33800000,
    0x7f800000, 0xff800000, 0x40490fdb, 0xc2f6e979, 0x3eaaaaab, 0x0f800000,
];
const NAN_BITS = [0x7fc00000, 0xffc00000, 0x7fc01234, 0xffd00001];
const n = BITS.length * BITS.length;
const a32 = new Uint32Array(n), b32 = new Uint32Array(n);
for (let i = 0; i < BITS.length; i++) for (let j = 0; j < BITS.length; j++) {
    a32[i * BITS.length + j] = BITS[i];
    b32[i * BITS.length + j] = BITS[j];
}
const a = new Float32Array(a32.buffer), b = new Float32Array(b32.buffer);
const out = new Float32Array(8 * n), outBits = new Uint32Array(out.buffer);

function hash(words, count) {
    let h = 0x811c9dc5;
    for (let i = 0; i < count; i++) {
        // A NaN counts as a NaN with its sign; its payload is an implementation choice.
        let w = words[i];
        if ((w & 0x7fffffff) > 0x7f800000) w = (w & 0x80000000) | 0x7fc00000;
        h = Math.imul(h ^ w, 0x01000193) >>> 0;
    }
    return h.toString(16).padStart(8, '0');
}

function arith(a, b, out, n) {
    for (let i = 0; i < n; i++) {
        const x = a[i], y = b[i];
        out[8 * i] = Math.fround(x + y);
        out[8 * i + 1] = Math.fround(x - y);
        out[8 * i + 2] = Math.fround(x * y);
        out[8 * i + 3] = Math.fround(x / y);
        out[8 * i + 4] = Math.fround(Math.sqrt(x));
        out[8 * i + 5] = Math.fround(x * 0.5);
        out[8 * i + 6] = Math.fround(0.25 - y);
        out[8 * i + 7] = Math.fround(x + 0.1);
    }
}

// Rounded values feeding rounded operations, as `squareAdd` does.
function chains(a, b, out, n) {
    for (let i = 0; i < n; i++) {
        const d = Math.fround(a[i] - b[i]);
        const s = Math.fround(d * d);
        const t = Math.fround(s + Math.fround(b[i] * b[i]));
        out[4 * i] = d;
        out[4 * i + 1] = s;
        out[4 * i + 2] = Math.fround(t / Math.fround(Math.sqrt(s)));
        out[4 * i + 3] = s + d;
    }
}

for (let round = 0; round < 12; round++) arith(a, b, out, n);
console.log('arith', hash(outBits, 8 * n));
for (let round = 0; round < 12; round++) chains(a, b, out, n);
console.log('chains', hash(outBits, 4 * n));

// With one NaN operand its sign propagates; with two, the result is a NaN.
const nanA = new Float32Array(new Uint32Array(NAN_BITS.length * BITS.length).buffer);
const nanB = new Float32Array(nanA.length), nanA32 = new Uint32Array(nanA.buffer);
const nanB32 = new Uint32Array(nanB.buffer);
for (let i = 0; i < NAN_BITS.length; i++) for (let j = 0; j < BITS.length; j++) {
    nanA32[i * BITS.length + j] = NAN_BITS[i];
    nanB32[i * BITS.length + j] = BITS[j];
}
for (let round = 0; round < 12; round++) {
    arith(nanA, nanB, out, nanA.length);
    check(out.subarray(0, 8 * nanA.length).every((v, k) => k % 8 !== 4 || Number.isNaN(v)), 'sqrt of NaN');
    arith(nanB, nanA, out.subarray(8 * nanA.length), nanA.length);
}
console.log('nan signs', hash(outBits, 16 * nanA.length));
const both = new Float32Array(new Uint32Array([0x7fc00000, 0xffc00000]).buffer);
for (let round = 0; round < 12; round++) {
    arith(both, both.subarray(1), out, 1);
    check(out.subarray(0, 8).every((v, k) => k > 4 || Number.isNaN(v)), 'NaN op NaN');
}

// A store between an element's load and its rounded use: the old value is used.
function stale(v, w, out) {
    for (let i = 0; i < v.length; i++) {
        const x = v[i], y = w[i];
        v[i] = 100;
        out[i] = Math.fround(x - y);
        v[i] = x;
    }
}
const v = new Float32Array([1, -2, 3, 4.5, -1, -2, -3, -4]), w = new Float32Array([-0.5, 0.5, -0.5, 0, 0, 0, 0, 0]);
const staleOut = new Float32Array(v.length);
for (let round = 0; round < 12; round++) stale(v, w, staleOut);
console.log('stale load', Array.from(staleOut).join(' '));

// The loop writes the element a loop-invariant load reads: `v[0]` changes at `j = 0`.
function inPlace(v) {
    for (let j = 0; j < v.length; j++) v[j] = Math.fround(v[0] - v[j]) - j;
}
let last;
for (let round = 0; round < 12; round++) {
    const u = new Float32Array([4, 3, 1.5, 1.25, 0, -1, -2, -3]);
    inPlace(u);
    last = Array.from(u).join(' ');
}
console.log('in place', last);
console.log('f32 ok');
