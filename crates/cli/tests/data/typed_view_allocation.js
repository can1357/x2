// RUN: --jit=off --baseline=off --gc-verify %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --gc-verify %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

function check(ok, label) { if (!ok) throw new Error(label); }

const bytes = new Uint8Array(80);
for (let i = 0; i < bytes.length; i++) bytes[i] = 65 + i % 26;
const decoder = new TextDecoder();
const target = new Uint8Array(20);

function decodeLoop(source, n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const at = i & 63;
        total += decoder.decode(source.subarray(at, at + 16)).charCodeAt(0);
    }
    return total;
}
function setLoop(source, n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const at = i & 63;
        target.set(source.subarray(at, at + 16), 2);
        total += target[17];
    }
    return total;
}
function searchLoop(source, n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const at = i & 63;
        total += source.subarray(at, at + 16).indexOf(90);
    }
    return total;
}
const quick = process.argv[2] === 'gc-stress';
const iterations = quick ? 24 : 4096;
let decoded = 0, copied = 0, indexed = 0;
for (let i = 0; i < iterations; i++) {
    const at = i & 63;
    decoded += 65 + at % 26;
    copied += 65 + (at + 15) % 26;
    const distance = 25 - at % 26;
    indexed += distance < 16 ? distance : -1;
}
for (let i = 0; i < 3; i++) {
    check(decodeLoop(bytes, iterations) === decoded, 'decode on fresh subarrays');
    check(setLoop(bytes, iterations) === copied, 'set from fresh subarrays');
    check(searchLoop(bytes, iterations) === indexed, 'indexOf on fresh subarrays');
}

function allocate(source, n) {
    let kept;
    for (let i = 0; i < n; i++) {
        const small = source.slice(i & 7, (i & 7) + 4);
        const large = source.slice(1, 49);
        const zeroed = new Uint8Array(16);
        check(zeroed[0] === 0 && small[1] === 66 + (i & 7) && large[47] === 87, 'fresh contents');
        zeroed[0] = 99;
        if ((i & 127) === 0) kept = {small, large, zeroed};
    }
    return kept;
}
function promoteWhileHot(source, n, byBuffer) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const part = source.slice(0, 4);
        const old = part[1];
        const alias = byBuffer ? new Uint8Array(part.buffer) : part.subarray();
        alias[1] = i & 127;
        total += part[1] - old;
    }
    return total;
}
for (const byBuffer of [true, false]) {
    const n = quick ? 16 : 256;
    const expected = (quick ? 7.5 : 63.5) * n - 66 * n;
    check(promoteWhileHot(bytes, n, byBuffer) === expected, 'reload bytes after backing promotion');
}

const encoded = new Uint8Array([0xef, 0xbb, 0xbf, 0xc2, 0xa3, 0xf0, 0x9f, 0x98, 0x80, 0x80, 0xe2, 0x82, 0x41, 0xed, 0xa0, 0x80]);
const windows = [
    [0, 5, '\u00a3'], [2, 5, '\ufffd\u00a3'], [3, 9, '\u00a3\u{1f600}'],
    [5, 8, '\ufffd'], [5, 9, '\u{1f600}'], [6, 10, '\ufffd\ufffd\ufffd\ufffd'],
    [9, 13, '\ufffd\ufffdA'], [10, 12, '\ufffd'], [13, 16, '\ufffd\ufffd\ufffd'],
    [0, 16, '\u00a3\u{1f600}\ufffd\ufffdA\ufffd\ufffd\ufffd'],
];
function decodeWindow(source, a, b, count) {
    let result;
    for (let i = 0; i < count; i++) result = decoder.decode(source.subarray(a, b));
    return result;
}
const windowRuns = quick ? 8 : 256;
for (const [a, b, text] of windows) {
    check(decodeWindow(encoded, a, b, windowRuns) === text, 'multibyte or malformed UTF-8 window');
}
const repeated = new Uint8Array(16 * 3);
for (let i = 0; i < 3; i++) repeated.set(encoded, i * 16);
const intact = '\ufeff' + windows[windows.length - 1][2];
check(decodeWindow(repeated, 0, repeated.length, windowRuns) === intact.slice(1) + intact + intact, 'long lossy span');

function finalView(n, size) {
    for (let i = 0; i < n; i++) {
        const view = new Uint16Array(size + (i & 1));
        if (i === n - 1) return view;
    }
}
const materialized = finalView(iterations, 4);
check(materialized.length === 5 && materialized.byteLength === 10 && materialized[4] === 0, 'exit restores small geometry');
check(materialized.buffer.byteLength === 10, 'exit restores small backing');
const big = finalView(iterations, 17);
check(big.length === 18 && big.buffer.byteLength === 36 && big[17] === 0, 'large immediate fallback');

const {small, large, zeroed} = allocate(bytes, iterations);
const sub = small.subarray(1, 3);
const buffer = sub.buffer;
check(buffer === small.buffer && buffer === sub.buffer && buffer !== bytes.buffer, 'slice and subarray identity');
sub[0] = 123;
check(small[1] === 123 && bytes[1] === 66, 'subarray aliases slice, not original');
const largeCopy = structuredClone(large);
check(largeCopy.buffer !== large.buffer && largeCopy[47] === large[47], 'clone privately backed view');
const clone = structuredClone({small, sub, buffer}, {transfer: [buffer]});
check(small.length === 0 && sub.length === 0 && buffer.detached, 'transfer detaches all aliases');
check(clone.small.buffer === clone.buffer && clone.sub.buffer === clone.buffer && clone.small[1] === 123, 'clone shares transferred buffer');
const note = Symbol('inline view property');
zeroed[note] = 17;
const moved = zeroed.buffer.transfer();
check(zeroed.length === 0 && new Uint8Array(moved)[0] === 99, 'first exposure followed by transfer');
check(zeroed[note] === 17 && Reflect.ownKeys(zeroed)[0] === note, 'expando survives promotion and detach');
const empty = new Uint8Array(0);
const emptyBuffer = empty.buffer;
check(emptyBuffer === empty.subarray().buffer && emptyBuffer !== empty.slice().buffer, 'empty view buffer identity');
emptyBuffer.transfer();
check(empty.buffer === emptyBuffer && emptyBuffer.detached, 'detached empty buffer identity');

const rab = new ArrayBuffer(8, {maxByteLength: 16});
const tracking = new Uint8Array(rab).subarray(1);
const fixed = tracking.subarray(1, 3);
rab.resize(12);
check(tracking.buffer === rab && fixed.buffer === rab && tracking.length === 11 && fixed.length === 2, 'shared resizable geometry');

// STDOUT: typed view allocation ok
console.log('typed view allocation ok');
