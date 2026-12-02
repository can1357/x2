// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always --deopt-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

import { getRandomSeed, setRandomSeed } from 'bun:jsc';

function check(ok, label) { if (!ok) throw new Error(label); }
function numeric(got, expected) {
    if (expected !== expected) return got !== got;
    return got === expected && (expected !== 0 || 1 / got === 1 / expected);
}
function throws(f, name, message) {
    try { f(); } catch (e) { return e.name === name && e.message === message; }
    return false;
}

const text = 'A😀B';
const starts = [3, 0, 2, 99, -7, 0];
const ends = [1, 2, 3, -4, 99, 0];
const substrings = ['😀', 'A\ud83d', '\ude00', text, text, ''];
for (let i = 0; i < 96; i++) {
    const k = i % 6;
    const sub = text.substring(starts[k], ends[k]);
    check(numeric(sub.charCodeAt(0), substrings[k].charCodeAt(0)), 'substring code unit ' + k);
    check(sub === substrings[k], 'substring clamp, swap and UTF-16 ' + k);
    check(text.substring(starts[k], ends[k]) === substrings[k], 'fused substring ' + k);
}
for (let i = 0; i < 96; i++) {
    const k = i & 1;
    check('alpha'.substring(k + 3, k + 1) === (k ? 'ph' : 'lp'), 'fused narrow substring');
    check('alpha'.substring(k + 4, k + 1).length === 3, 'fused substring length');
}
check(text.substring() === text && text.substring(1, undefined) === '😀B', 'omitted substring bounds');
check(text.substring(NaN, 2) === 'A\ud83d' && text.substring(2.5, NaN) === 'A\ud83d', 'noninteger substring bounds');
check(throws(() => text.substring(Symbol()), 'TypeError', 'Cannot convert a symbol to a number'), 'substring symbol');

const digits = ['12345px', '\u00a0+18', '\ufeff\u2003-0x0', '\u2028\u3000+12', '\u180e11', '0x10tail',
    '0x', '10102', 'zZ', '-1', '12', '12', '12', '12', '\u00a012\u0661', '123😀',
    '9999999999999999999999999999999999999999999999999', '\u2003900719925474099267',
    'ffffffffffffffff000000000000000001', '2111111111133432341211325124313121511513531'];
const radices = [10, 0, 0, 10, 0, 16, 16, 2, 36, 36, 4294967298, 1, 37, -2, 10, 10, 10, 10, 16, 7];
const parsed = [12345, 18, -0, 12, NaN, 16, NaN, 10, 1295, -1, 1, NaN, NaN, NaN, 12, 123,
    1e49, 900719925474099300, 8.711228593176025e40, 6.759425453211395e35];
for (let i = 0; i < 100; i++) {
    const k = i % 20;
    check(numeric(parseInt(digits[k], radices[k]), parsed[k]), 'parseInt radix or precision ' + k);
    check(Number.parseInt('0x1' + (i & 7)) === 16 + (i & 7), 'Number.parseInt implicit hex');
    check(parseInt(i - 50, 10) === i - 50, 'parseInt immediate Number');
}
check(parseInt === Number.parseInt && Number.parseInt.length === 2, 'shared parseInt function');
check(parseInt('12', 2.8) === 1 && parseInt('12', Infinity) === 12 && parseInt('12', null) === 12,
    'radix conversion');
check(parseInt('12', true) !== parseInt('12', true) && parseInt('12', undefined) === 12, 'invalid and undefined radices');
let order = '';
check(parseInt({ toString() { order += 's'; return '12'; } }, { valueOf() { order += 'r'; return 3; } }) === 5
    && order === 'sr', 'parseInt string coercion before radix');
check(throws(() => parseInt(Symbol(), { valueOf() { throw new Error('radix'); } }), 'TypeError',
    'Cannot convert a symbol to a string'), 'parseInt failing string coercion');
function repeatedParse(radix) {
    let n = 0;
    for (let i = 0; i < 32; i++) n += parseInt('12', radix);
    return n;
}
check(repeatedParse(undefined) === 384, 'parseInt hot default radix');
let conversions = 0;
check(repeatedParse({ valueOf() { conversions++; return 3; } }) === 160 && conversions === 32,
    'parseInt radix guard preserves coercion');

const left = new Float64Array([0, -0, NaN, -NaN, 2.25, Infinity]);
const right = new Float64Array([-0, -0, -NaN, 0.0, 2.25, -Infinity]);
const same = [false, true, true, false, true, false];
for (let i = 0; i < 96; i++) {
    const k = i % 6;
    check(Object.is(left[k], right[k]) === same[k], 'Object.is Number ' + k);
    check(Object.is(i & 3, 3) === ((i & 3) === 3), 'Object.is integer');
}
const obj = {};
const sym = Symbol('same');
check(Object.is(obj, obj) && !Object.is(obj, {}) && Object.is(sym, sym) && !Object.is(sym, Symbol('same')),
    'Object.is object and symbol identity');
check(Object.is(1000000000000000009n, 1000000000000000009n) && !Object.is(2n, 2) && Object.is('ab', 'a' + 'b'),
    'Object.is primitive content and types');
check(!Object.is(0, -0.0) && Object.is(0, 0.0) && Object.is() && !Object.is(null), 'Object.is input defaults');
check(Object.is.length === 2 && Object.is.name === 'is', 'Object.is metadata');

const bases = [NaN, -0, -0, -0, -Infinity, -Infinity, 1, -1, 2, -2, Infinity, -2];
const powers = [0, 3, -3, 0.5, 0.5, -3, Infinity, -Infinity, NaN, 3, -2, 0.5];
const exponentiated = [1, -0, -Infinity, 0, Infinity, -0, NaN, NaN, NaN, -8, 0, NaN];
const signs = [NaN, -0, -0, -0, -1, -1, 1, -1, 1, -1, 1, -1];
for (let i = 0; i < 96; i++) {
    const k = i % 12;
    check(numeric(Math.pow(bases[k], powers[k]), exponentiated[k]), 'Math.pow edge ' + k);
    check(numeric(Math.sign(bases[k]), signs[k]), 'Math.sign edge ' + k);
    check(Math.sign(i - 48) === (i < 48 ? -1 : i > 48 ? 1 : 0), 'Math.sign integer');
    check(Math.pow((i & 7) + 1, 3) === ((i & 7) + 1) ** 3, 'Math.pow integer');
    const v = (i & 7) - 4;
    check(Math.sign(Math.pow(v, 3)) === (v < 0 ? -1 : v > 0 ? 1 : 0), 'Math sign of exponentiation');
    check(Math.sign((i & 1) === 1) === (i & 1), 'Math sign of boolean expression');
}
check(numeric(Math.pow(4), NaN) && numeric(Math.sign(), NaN) && numeric(Math.sign(null), 0), 'missing Math arguments');

const fractional = new Float64Array([0.25, 1.25, 2.25, 4, 0.5, -0.5, -3.25, NaN, Infinity, -Infinity, 1001]);
const fractionalPowers = [1.7439556373798932, 16.131589645764013, 149.2172042233171, 7320.94140625,
    3.0413812651491097, 0.3287979746107146, 0.000724501632843318, NaN, Infinity, 0, Infinity];
for (let i = 0; i < 110; i++) {
    const k = i % 11;
    check(numeric(Math.pow(9.25, fractional[k]), fractionalPowers[k]), 'Math.pow varying exponent ' + k);
}
function cube(base) {
    let n = 0;
    for (let i = 0; i < 64; i++) n = Math.pow(base + (i & 1), 3);
    return n;
}
check(cube(3) === 64 && cube(1048576) === 1152924803144876000 && cube(-1048577) === -1152921504606847000,
    'Math.pow integer specialization exits on overflow');
check(throws(() => Math.pow(2n, 3n), 'TypeError', "Conversion from 'BigInt' to 'number' is not allowed."),
    'Math.pow does not perform BigInt exponentiation');
check(throws(() => Math.sign(Symbol()), 'TypeError', 'Cannot convert a symbol to a number'), 'Math.sign symbol');
order = '';
check(Math.pow({ valueOf() { order += 'x'; return 2; } }, { valueOf() { order += 'y'; return 3; } }) === 8
    && order === 'xy', 'Math.pow coercion order');

const axes = [0, 3, 1e308, 1e-300, NaN, Infinity, NaN];
const others = [0, 4, 1e308, 1e-300, Infinity, NaN, 3];
const norms = [0, 5, 1.4142135623730951e308, 1.414213562373095e-300, Infinity, Infinity, NaN];
for (let i = 0; i < 98; i++) {
    const k = i % 7;
    check(numeric(Math.hypot(axes[k], others[k]), norms[k]), 'Math.hypot pair ' + k);
    check(numeric(Math.hypot(i & 1 ? -0 : -5), i & 1 ? 0 : 5), 'Math.hypot abs');
    check(numeric(Math.hypot(axes[k], others[k], 0), norms[k]), 'Math.hypot triple ' + k);
    check(Math.hypot(i & 1 ? 3 : -3, 4, 0, 0, 12) === 13, 'Math.hypot variadic');
    check(Math.hypot(3, axes[k], others[k], Infinity) === Infinity, 'Math.hypot variadic infinity');
}
check(numeric(Math.hypot(), 0) && numeric(Math.hypot(-0, -0, -0, -0), 0), 'zero Math.hypot');
check(numeric(Math.hypot(1, NaN, 2, 3), NaN) && Math.hypot(2, 3, 6) === 7, 'mixed Math.hypot');
// A trailing zero does not change the norm, including where a square itself would overflow or underflow.
check(Math.hypot(1e154, 1e154, 0) === 1.414213562373095e154, 'Math.hypot near overflowing squares');
check(Math.hypot(Number.MIN_VALUE, 0, 0) === Number.MIN_VALUE, 'Math.hypot subnormal');
check(throws(() => Math.hypot(Infinity, { valueOf() { throw new Error('later'); } }), 'Error', 'later'),
    'Math.hypot still coerces after Infinity');

setRandomSeed(951);
const expected = [];
for (let i = 0; i < 96; i++) {
    Reflect.apply(Math.random, undefined, []);
    expected.push(Reflect.apply(Math.random, undefined, []));
}
setRandomSeed(951);
for (let i = 0; i < 96; i++) {
    Math.random();
    const got = Math.random(i);
    check(got >= 0 && got < 1 && got === expected[i], 'Math.random preserves every generator advance ' + i);
}

for (let i = 0; i < 96; i++) {
    setRandomSeed(i);
    const first = Math.random();
    Math.random();
    setRandomSeed(i);
    check(getRandomSeed() === i && Math.random() === first, 'Math.random honors each reseed ' + i);
}

console.log('tier2 builtins ok');
// STDOUT: tier2 builtins ok
