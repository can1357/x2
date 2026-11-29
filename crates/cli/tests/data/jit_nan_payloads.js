// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --jit-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --gc-stress %s
// STDOUT: nan payloads ok

// NaN bit patterns read from typed arrays (signaling, payload-carrying, negative, and
// negative quiet NaNs whose payload reaches the VM's tagged range) flow through arithmetic,
// containers, calls, exits and side traces. Wherever such a value becomes a Number again it
// is a NaN whose bits are the canonical quiet NaN with its sign, never a tagged value.

function check(ok, label) { if (!ok) throw new Error(label); }

// [high word, low word] of each binary64 pattern; the NaNs first.
const WORDS = [
    [0x7ff80000, 1], [0x7ff00000, 1], [0xfff88000, 1], [0xfffc1234, 0x56789abc],
    [0xfff00000, 1], [0xffffffff, 0xffffffff], [0x7fffffff, 0xffffffff], [0xfff80000, 1],
    [0x3ff80000, 0], [0x80000000, 0],
];
const NANS = 8;
const raw = new ArrayBuffer(8 * WORDS.length), words = new Uint32Array(raw), f64 = new Float64Array(raw);
WORDS.forEach(([high, low], k) => { words[2 * k] = low; words[2 * k + 1] = high; });
// Binary32 patterns: quiet with payload, signaling, negative signaling, negative quiet, all ones.
const F32_WORDS = [0x7fc00001, 0x7f800001, 0xff800005, 0xffc12345, 0xffffffff, 0x3fc00000];
const raw32 = new ArrayBuffer(4 * F32_WORDS.length), words32 = new Uint32Array(raw32), f32 = new Float32Array(raw32);
F32_WORDS.forEach((word, k) => { words32[k] = word; });

const view = new DataView(new ArrayBuffer(8));
// Whether `v` is the canonical NaN of sign `negative`, read through a DataView.
function canonical(v, negative) {
    if (typeof v !== 'number' || v === v) return false;
    view.setFloat64(0, v, true);
    return view.getUint32(0, true) === 0 && view.getUint32(4, true) === (negative ? 0xfff80000 : 0x7ff80000);
}
const negative64 = k => WORDS[k][0] >>> 31 === 1;
const negative32 = k => F32_WORDS[k] >>> 31 === 1;
// The value pattern `k` should produce (`scale` = 2 is `x * 2`, -1 is `-x`).
function expect(v, k, scale, negative, label) {
    const finite = negative === null;
    if (finite) {
        check(Object.is(v, f64[k] * scale), label + ' ' + k);
    } else {
        check(canonical(v, scale < 0 ? !negative : negative), label + ' ' + k);
    }
}

class Cell { constructor() { this.v = 0; this.w = 0; } }
function passed(x) { return [x]; }

// Loads into lists, fields, Maps, literals, calls and closures.
function spread(n) {
    const list = [], fields = [], map = new Map(), literals = [], calls = [], closures = [];
    const keys = new Map(), members = new Set();
    for (let i = 0; i < n; i++) {
        const k = i % WORDS.length;
        const x = f64[k];
        const y = x * 2;
        list.push(y);
        const cell = new Cell();
        cell.v = x;
        cell.w = -x;
        fields.push(cell);
        map.set(i, x);
        literals.push({ a: x, b: y });
        calls.push(passed(y));
        closures.push(() => x);
        keys.set(x, i);
        members.add(y);
    }
    return { list, fields, map, literals, calls, closures, keys, members };
}

function verifySpread(n) {
    const s = spread(n);
    // Every NaN is one key (SameValueZero), whatever its payload; so are 0 and -0.
    let last = n - 1;
    while (last % WORDS.length >= NANS) last--;
    check(s.keys.size === 3 && s.keys.get(NaN) === last && s.members.size === 3 && s.members.has(NaN), 'keys');
    for (let i = 0; i < n; i++) {
        const k = i % WORDS.length, sign = k < NANS ? negative64(k) : null;
        expect(s.list[i], k, 2, sign, 'list');
        expect(s.fields[i].v, k, 1, sign, 'field');
        expect(s.fields[i].w, k, -1, sign, 'negated field');
        expect(s.map.get(i), k, 1, sign, 'map');
        expect(s.literals[i].a, k, 1, sign, 'literal');
        expect(s.literals[i].b, k, 2, sign, 'literal product');
        expect(s.calls[i][0], k, 2, sign, 'argument');
        expect(s.closures[i](), k, 1, sign, 'closure');
    }
}

// Helpers taking and returning doubles, string conversion, identity.
function helpers(n) {
    let ok = 0;
    for (let i = 0; i < n; i++) {
        const k = i % NANS, x = f64[k];
        const s = Math.sin(x), m = Math.max(x, 1), r = Math.fround(x), q = x ** 2;
        if ([s, m, r, q].every(v => canonical(v, false) || canonical(v, true))) ok += 1;
        if (canonical(r, negative64(k)) && canonical(-r, !negative64(k))) ok += 1;
        if (String(x) === 'NaN' && x + '' === 'NaN' && Object.is(x, NaN) && [x].includes(NaN)) ok += 1;
        if (Number.isNaN(x) && !Number.isInteger(x) && typeof x === 'number') ok += 1;
    }
    return ok;
}

// A guard exit with payload NaNs live: the loop leaves at a string element.
function exits(n) {
    const mixed = [];
    for (let i = 0; i < n; i++) mixed.push(i % NANS);
    mixed.push('stop');
    let last = 0, lastNeg = 0, k = 0;
    for (const at of mixed) {
        if (typeof at !== 'number') break;
        k = at;
        last = f64[k] + 1;
        lastNeg = -f64[k];
    }
    return [last, lastNeg, k];
}

// A side trace that becomes hot after its parent, entered with payload NaNs in registers.
function sides(n) {
    const out = [];
    let carried = f64[0];
    for (let i = 0; i < n; i++) {
        const k = i % NANS, x = f64[k] * 3;
        if (i >= n >> 1) {
            out.push(x, carried);
        }
        carried = x;
    }
    return out;
}

// Generators keep the values they yield in their frames.
function* produce(n) {
    for (let i = 0; i < n; i++) yield f64[i % NANS] / 2;
}

// An object field updated every iteration (its store may be deferred to the exits).
function updates(n) {
    const box = { v: 0 };
    for (let i = 0; i < n; i++) box.v = f64[i % NANS] - 1;
    return box;
}

// Binary32 elements: loads widen payloads; copies between binary32 arrays write the
// canonical binary32 NaN (as boxing then storing does); binary64 copies stay signed NaNs.
function floats32(n) {
    const into = new Float32Array(F32_WORDS.length), bits = new Uint32Array(into.buffer);
    const wide = new Float64Array(F32_WORDS.length), wideBits = new Uint32Array(wide.buffer);
    const seen = [];
    for (let i = 0; i < n; i++) {
        const k = i % F32_WORDS.length, x = f32[k];
        into[k] = x;
        wide[k] = x + 0;
        seen.push(x);
    }
    for (let k = 0; k < F32_WORDS.length; k++) {
        const nan = k < 5;
        check(!nan || bits[k] === (negative32(k) ? 0xffc00000 : 0x7fc00000), 'binary32 copy ' + k);
        check(nan || bits[k] === F32_WORDS[k], 'binary32 number ' + k);
        check(!nan || (wide[k] !== wide[k] && wideBits[2 * k + 1] >>> 31 === (negative32(k) ? 1 : 0)), 'binary64 copy ' + k);
    }
    for (let i = 0; i < n; i++) {
        const k = i % F32_WORDS.length;
        check(k < 5 ? canonical(seen[i], negative32(k)) : seen[i] === 1.5, 'binary32 load ' + k);
    }
}

const N = 96;
verifySpread(N);
check(helpers(N) === 4 * N, 'helpers');
for (let round = 0; round < 3; round++) {
    const [last, lastNeg, k] = exits(N + round);
    check(canonical(last, negative64(k)) && canonical(lastNeg, !negative64(k)), 'exit');
}
const side = sides(N);
for (let j = 0; j < side.length; j += 2) {
    const i = (N >> 1) + j / 2, k = i % NANS, before = (i + NANS - 1) % NANS;
    check(canonical(side[j], negative64(k)), 'side trace ' + i);
    check(canonical(side[j + 1], negative64(before)), 'carried ' + i);
}
let index = 0;
for (const v of produce(N)) {
    check(canonical(v, negative64(index % NANS)), 'generator ' + index);
    index++;
}
for (const n of [N, N + 1, N + 5]) {
    check(canonical(updates(n).v, negative64((n - 1) % NANS)), 'deferred field ' + n);
}
floats32(N);
// The sources were only read.
WORDS.forEach(([high, low], k) => check(words[2 * k] === low && words[2 * k + 1] === high, 'source ' + k));
console.log('nan payloads ok');
