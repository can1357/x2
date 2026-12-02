// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: Bun text utilities ok

const {stripANSI, stringWidth, hash} = Bun;
function check(ok, message) { if (!ok) throw new Error(message); }
function typeError(run, message, code) {
    try { run(); } catch (e) {
        check(e instanceof TypeError && e.message === message && e.code === code, String(e));
        return;
    }
    throw new Error('expected TypeError');
}

// Values, option order and public descriptors probed on Bun 1.4.5.
for (const [name, length] of [['stripANSI', 1], ['stringWidth', 2], ['hash', 1]]) {
    const prop = Object.getOwnPropertyDescriptor(Bun, name);
    check(prop.writable && prop.enumerable && !prop.configurable, `${name} descriptor`);
    for (const [key, val] of [['name', name], ['length', length]]) {
        const desc = Object.getOwnPropertyDescriptor(prop.value, key);
        check(desc.value === val && !desc.writable && !desc.enumerable && desc.configurable, `${name}.${key}`);
    }
}
for (const name of ['wyhash', 'crc32', 'xxHash32', 'xxHash64']) {
    const prop = Object.getOwnPropertyDescriptor(hash, name);
    check(prop.writable && prop.enumerable && prop.configurable && prop.value.name === name && prop.value.length === 1, name);
}
check(hash.wyhash !== hash, 'distinct wyhash function');
check(hash.crc32('abc', 42) === 16679668 && hash.xxHash32('abc', 42) === 21474302
    && hash.xxHash64('abc', 42) === 1423657621850124518n, 'seeded hash members');
check(stripANSI() === 'undefined' && stringWidth() === 0, 'missing text');
for (const [input, text] of [[null, 'null'], [true, 'true'], [42, '42'], [42n, '42'], [new String('abc'), 'abc'],
    [['ab', 'c'], 'ab,c'], [new ArrayBuffer(3), '[object ArrayBuffer]'], [new DataView(new ArrayBuffer(3)), '[object DataView]']]) {
    check(stripANSI(input) === text && stringWidth(input) === text.length, `coercion to ${text}`);
}
check(stripANSI({toString() { return '\x1b[31mred\x1b[0m'; }}) === 'red', 'strip coerced ANSI');
const bad = {toString() { return Symbol('not text'); }};
for (const fn of [stripANSI, stringWidth, hash]) {
    for (const value of [Symbol('test'), bad]) typeError(() => fn(value), 'Cannot convert a symbol to a string');
}
const traceOpts = [];
const input = {toString() { traceOpts.push('text'); return 'Ω'; }};
const options = {
    get countAnsiEscapeCodes() { traceOpts.push('ansi'); return false; },
    get ambiguousIsNarrow() { traceOpts.push('ambiguous'); return false; },
    get perCodePoint() { traceOpts.push('point'); return false; },
};
check(stringWidth(undefined, options) === 0 && stringWidth('', options) === 0 && traceOpts.length === 0, 'empty input skips options');
check(stringWidth(input, options) === 2 && traceOpts.join() === 'text,ansi,ambiguous,point', 'option getter order');
const proto = {get ambiguousIsNarrow() { return this.narrow; }};
const inherited = Object.create(proto);
inherited.narrow = false;
check(stringWidth('Ω', inherited) === 2, 'inherited getter receiver');
Object.prototype.ambiguousIsNarrow = false;
try {
    check(stringWidth('Ω', {}) === 1 && stringWidth('Ω', Object.prototype) === 2, 'prototype cutoff');
} finally { delete Object.prototype.ambiguousIsNarrow; }
const changes = [];
const proxy = new Proxy({}, {
    get(_, key) { changes.push(key); return key === 'ambiguousIsNarrow' ? false : undefined; },
    getPrototypeOf() { throw new Error('unexpected getPrototypeOf'); },
    getOwnPropertyDescriptor() { throw new Error('unexpected getOwnPropertyDescriptor'); },
});
check(stringWidth('abc', proxy) === 3 && changes.join() === 'countAnsiEscapeCodes,ambiguousIsNarrow,perCodePoint', 'proxy options');
for (const countAnsiEscapeCodes of [false, true]) {
    for (const ambiguousIsNarrow of [false, true]) {
        const opts = {countAnsiEscapeCodes, ambiguousIsNarrow};
        check(stringWidth(' ~ABC09', opts) === 7, 'printable ASCII options');
        check(stringWidth('\x1b[31mΩ\x1b[0m', opts) === (countAnsiEscapeCodes ? 7 : 0) + (ambiguousIsNarrow ? 1 : 2), 'ANSI and ambiguous options');
    }
}
check(stringWidth('Ω', {ambiguousIsNarrow: ''}) === 1 && stringWidth('Ω', {ambiguousIsNarrow: 0}) === 2, 'option truthiness');
check(stringWidth('❤️\xad', {perCodePoint: true}) === 2 && stringWidth('❤️\xad') === 2, 'per-code-point mode');

const digest = 190542993387777138n;
const padded = new Uint8Array([33, 97, 98, 99, 33]);
for (const value of ['abc', new String('abc'), ['abc'], {toString() { return 'abc'; }}, padded.subarray(1, 4),
    padded.buffer.slice(1, 4), new DataView(padded.buffer, 1, 3), new Blob(['a', 'bc'])]) {
    check(hash(value) === digest && hash.wyhash(value) === digest, 'wyhash of abc');
}
check(hash(true) === 9352061591068444315n && hash(42) === 50557600398144972n && hash(42n) === hash(42), 'hash ToString');
check(hash('é🙂\ud800') === 12326513657018581861n, 'hash Unicode and lone surrogate');
check(hash(new SharedArrayBuffer(3)) === 17548848093316581979n, 'shared hash');
for (const value of [undefined, null]) typeError(() => hash(value), 'data must be a string, ArrayBuffer, ArrayBufferView or Blob', 'ERR_INVALID_ARG_TYPE');
typeError(() => hash(Bun.file('not-a-loaded-blob')), 'File blob cannot be used here', 'ERR_INVALID_ARG_TYPE');
const seeds = [
    [0, digest], [0n, digest], [1, 15845266463262922167n], [1n, 15845266463262922167n],
    [-1, 968329955423871777n], [1.9, 15845266463262922167n], [-1.9, 968329955423871777n], [-0, digest],
    [NaN, digest], [Infinity, 968329955423871777n], [-Infinity, digest], [2 ** 64, 968329955423871777n],
    [2 ** 64 - 2048, 4024332792084641626n], [-(2 ** 64) - 4096, 16809066911252265559n], [-1e20, 16166632783781202647n],
    [-1n, 968329955423871777n], [2n ** 64n, digest], [2n ** 100n + 1n, 15845266463262922167n],
    [-(2n ** 100n) + 1n, 15845266463262922167n], [undefined, digest], [null, digest], [true, digest],
    ['1', digest], [Symbol('seed'), digest], [{valueOf() { throw new Error('seed must not coerce'); }}, digest],
];
for (const [seed, expected] of seeds) check(hash('abc', seed) === expected && hash.wyhash('abc', seed) === expected, 'seed conversion');
const detached = padded.buffer.slice(0);
const detachedView = new DataView(detached, 1, 3);
const detachedArray = new Uint8Array(detached, 1, 3);
detached.transfer();
const emptyDigest = 290873116282709081n;
for (const view of [detached, detachedView, detachedArray]) check(hash(view) === emptyDigest, 'detached hash');
const growable = new ArrayBuffer(4, {maxByteLength: 8});
const tracking = new Uint8Array(growable, 1);
tracking.set([97, 98, 99]);
const fixed = new Uint8Array(growable, 1, 3);
const fixedView = new DataView(growable, 1, 3);
check(hash(tracking) === digest, 'live tracking view');
function hashTransition(view) {
    for (let i = 0; i < 80; i++) {
        if (i === 40) growable.resize(1);
        check(hash(view, 0) === (i < 40 ? digest : emptyDigest), 'hash after resize');
    }
}
hashTransition(fixed);
check(hash(fixedView) === emptyDigest && hash(tracking) === emptyDigest, 'out of bounds and short tracking');
class Bytes extends Uint8Array {}
function seeded(source) {
    const expected = [968329955423871777n, digest, 15845266463262922167n];
    for (let i = 0; i < 160; ++i) check(hash(source, (i % 3) - 1) === expected[i % 3], 'traced seed');
}
seeded('abc');
seeded(new Bytes([97, 98, 99]));
seeded(padded.subarray(1, 4));
const sharedView = new Uint8Array(new SharedArrayBuffer(3));
sharedView.set([97, 98, 99]);
seeded(sharedView);
function hashWords(view) {
    for (let i = 0; i < 80; i++) check(hash(view, -1) === 1676393595092755521n, 'wide view hashes bytes, not elements');
}
hashWords(new Uint16Array([0x6261, 0x63]));
function hashWhole(buffer) {
    for (let i = 0; i < 100; i++) {
        if (i === 40) buffer.resize(0);
        if (i === 60) buffer.resize(3);
        if (i === 80) buffer.transfer();
        const expected = i < 40 ? digest : i >= 60 && i < 80 ? 17548848093316581979n : emptyDigest;
        check(hash(buffer) === expected, 'hash live ArrayBuffer after resize or transfer');
    }
}
const whole = new ArrayBuffer(3, {maxByteLength: 8});
new Uint8Array(whole).set([97, 98, 99]);
hashWhole(whole);
function changingShape() {
    const opts = {ambiguousIsNarrow: false};
    for (let i = 0; i < 160; i++) {
        if (i === 80) Object.defineProperty(opts, 'ambiguousIsNarrow', {get() { return true; }});
        if (i < 80) opts.ambiguousIsNarrow = (i & 1) !== 0;
        check(stringWidth('Ω', opts) === ((i >= 80 || i & 1) ? 1 : 2), 'trace sees option changes');
    }
}
changingShape();
function stripBatch(clean, dirty) {
    for (let i = 0; i < 160; i++) {
        const input = i < 80 ? clean : dirty;
        check(stripANSI(input) === clean, 'clean strip trace exits for C1');
    }
}
const cleanText = 'x'.repeat(65) + 'Ω🙂';
stripBatch(cleanText, 'x'.repeat(65) + '\x9dtitle\x9cΩ🙂');
for (const [encoded, plain] of [
    ['pre\x1b 🙂post', 'pre\ude42post'],
    ['pre\x1b \x1b[31mred', 'prered'],
    ['pre\x1b🙂post', 'pre🙂post'],
    ['pre\x1b\x9b31mx', 'prex'],
    ['pre\x9d字\x1b[31mx', 'prex'],
    ['pre\x90\x07字\x9cpost', 'prepost'],
    ['pre\x9d\x18post', 'prepost'],
    ['pre\x9b\x7f\x9cpost', 'prepost'],
    ['pre\x1b[31', 'pre'],
    ['\x1b 🙂\x1b[0m', '\ude42'],
    ['\x1b[31mé\x1b[0m'.repeat(24), 'é'.repeat(24)],
]) check(stripANSI(encoded) === plain, 'strip escape grammar and compact output');

// The scalar x2 implementation and Bun 1.4.5 gave these two digests over the same inputs.
function textDigests() {
    let state = 0x9521e48b | 0;
    function next() {
        state ^= state << 13;
        state ^= state >>> 17;
        state ^= state << 5;
        return state >>> 0;
    }
    function mix(h, n) { return Math.imul(h ^ n, 16777619) >>> 0; }
    const palette = ['\t', '\x7f', '\x9c', '\x99', 'a', 'é', 'Ω', '红', '\u011b', '\u0190', '\u019f', '\u0301',
        '\x1b[31m', '\x1b]title\x07', '\x903\x9c', '\x98s\x9c', '\x9b0m', '\x9dt\x9c', '\x9ep\x9c', '\x9fa\x9c',
        '❤️', '😀', '👩🏽‍💻', '🇧🇷'];
    const count = {countAnsiEscapeCodes: true};
    const wide = {ambiguousIsNarrow: false};
    const both = {countAnsiEscapeCodes: true, ambiguousIsNarrow: false};
    const point = {perCodePoint: true};
    let strip = 2166136261, columns = 2166136261;
    for (let i = 0; i < 384; ++i) {
        let text = '';
        const n = next() % 193;
        for (let j = 0; j < n; ++j) {
            const code = next();
            text += (i % 3 !== 0 && code % 19 === 0) ? palette[next() % palette.length] : String.fromCharCode(32 + code % 95);
        }
        const plain = stripANSI(text);
        strip = mix(strip, plain.length);
        for (let j = 0; j < plain.length; ++j) strip = mix(strip, plain.charCodeAt(j));
        columns = mix(columns, stringWidth(text));
        columns = mix(columns, stringWidth(text, count));
        columns = mix(columns, stringWidth(text, wide));
        columns = mix(columns, stringWidth(text, both));
        columns = mix(columns, stringWidth(text, point));
    }
    return [strip, columns];
}
const [stripped, columns] = textDigests();
check(stripped === 384549140 && columns === 3534075462, 'randomized terminal text');
console.log('Bun text utilities ok');
