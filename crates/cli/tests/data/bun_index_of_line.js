// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

function check(ok, message) { if (!ok) throw new Error(message); }

// Expectations probed on Bun 1.4.5.
const { indexOfLine } = Bun;
const bytes = text => new TextEncoder().encode(text);
const lines = bytes('a\nb\n');
const cases = [
    [bytes('a\r\nb'), undefined, 2],
    [bytes('a\rb'), undefined, -1],
    [bytes('abc'), undefined, -1],
    [lines, 2, 3], [lines, 1, 1], [lines, 2n, 3], [lines, -1, 1], [lines, -100, 1],
    [lines, 1.7, 1], [lines, 3.9, 3], [lines, NaN, 1], [lines, Infinity, -1], [lines, -Infinity, 1],
    [lines, '2', 3], [lines, 'x', 1], [lines, null, 1], [lines, true, 1], [lines, {valueOf() { return 2; }}, 3],
    [lines, 2 ** 32 + 1, -1], [lines, 4, -1], [lines, -1n, 1], [lines, 2n ** 70n, -1], [lines, -(2n ** 70n), 1],
    [bytes('ab\nc').buffer, undefined, 2],
    [new DataView(bytes('xyab\nc').buffer, 2), undefined, 2],
    [bytes('x\nab\nc').subarray(2), undefined, 2],
    [new Uint16Array([0x0a61, 0x0a0a]), undefined, 1],
    [new Float64Array([1, 2]), undefined, -1],
    [new BigInt64Array([10n, 10n]), undefined, 0],
    [new Uint8Array(0), undefined, -1],
    [new Uint8Array([0xe0, 10]), undefined, 1],
    [bytes('😋\n'), undefined, 4],
];
for (const [buffer, offset, expected] of cases) {
    const got = offset === undefined ? indexOfLine(buffer) : indexOfLine(buffer, offset);
    check(got === expected, `indexOfLine(${buffer.constructor.name}, ${String(offset)}): ${got} != ${expected}`);
}

for (const bad of [undefined, null, 'a\nb', 5, [97, 10], {}]) {
    let coerced = false;
    try {
        indexOfLine(bad, {valueOf() { coerced = true; return 0; }});
        check(false, `no error for ${String(bad)}`);
    } catch (e) {
        check(e instanceof TypeError && e.code === 'ERR_INVALID_ARG_TYPE'
            && e.message === 'buffer must be an ArrayBuffer or ArrayBufferView', `error for ${String(bad)}`);
    }
    check(!coerced, 'the buffer is checked before the offset');
}
let threw = false;
try { indexOfLine(lines, Symbol()); } catch (e) { threw = e instanceof TypeError; }
check(threw, 'symbol offset');

const detachable = new ArrayBuffer(4);
new Uint8Array(detachable).set([1, 10, 1, 10]);
const view = new Uint8Array(detachable);
check(indexOfLine(view, {valueOf() { detachable.transfer(); return 0; }}) === -1, 'detached by the offset');
check(indexOfLine(view) === -1, 'detached');
const growable = new ArrayBuffer(4, {maxByteLength: 8});
const tracking = new Uint8Array(growable);
growable.resize(6);
tracking[5] = 10;
check(indexOfLine(tracking) === 5, 'length-tracking view');

const descriptor = Object.getOwnPropertyDescriptor(Bun, 'indexOfLine');
check(descriptor.writable && descriptor.enumerable && !descriptor.configurable, 'descriptor');
check(indexOfLine.length === 1 && indexOfLine.name === 'indexOfLine', 'length and name');

// Counting lines with compiled calls, against a byte loop, for short and long lines, wider
// views (byte offsets) and buffers the trace leaves to the native.
function countLines(buffer) {
    let n = 0;
    for (let i = indexOfLine(buffer); i !== -1; i = indexOfLine(buffer, i + 1)) n++;
    return n;
}
function newlines(view) {
    let n = 0;
    for (let i = 0; i < view.length; i++) if (view[i] === 10) n++;
    return n;
}
for (const length of [1, 2, 15, 16, 17, 63, 64, 65, 200]) {
    const text = new Uint8Array(5000).fill(120);
    for (let i = length - 1; i < text.length; i += length) text[i] = 10;
    text[4999] = 0xe0;
    const expected = newlines(text);
    check(countLines(text) === expected, `lines of ${length}`);
    check(countLines(text.subarray(3)) === newlines(text.subarray(3)), `shifted lines of ${length}`);
    check(countLines(text.buffer) === expected, `ArrayBuffer lines of ${length}`);
    check(countLines(new Uint16Array(text.buffer, 0, 2500)) === expected, `Uint16Array lines of ${length}`);
}

// STDOUT: indexOfLine ok
console.log('indexOfLine ok');
