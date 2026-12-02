// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

function check(ok, message) { if (!ok) throw new Error(message); }

// `%TypedArray%.prototype` searches of every kind against an element-by-element scan, over
// windows that start, end and hit inside and across the 16- and 64-byte vector steps.
function reference(view, value, from, mode) {
    const length = view.length;
    if (from !== undefined) from = Math.trunc(from);
    if (mode === 'lastIndexOf') {
        let k = from === undefined ? length - 1 : from >= 0 ? Math.min(from, length - 1) : length + from;
        for (; k >= 0; k--) if (view[k] === value) return k;
        return -1;
    }
    let k = from === undefined ? 0 : from >= 0 ? from : Math.max(length + from, 0);
    for (; k < length; k++) {
        const item = view[k];
        if (item === value || (mode === 'includes' && item !== item && value !== value)) {
            return mode === 'includes' ? true : k;
        }
    }
    return mode === 'includes' ? false : -1;
}

function search(view, value, from, mode) {
    if (mode === 'includes') return from === undefined ? view.includes(value) : view.includes(value, from);
    if (mode === 'indexOf') return from === undefined ? view.indexOf(value) : view.indexOf(value, from);
    return from === undefined ? view.lastIndexOf(value) : view.lastIndexOf(value, from);
}

const kinds = [
    [Int8Array, [-128, -1, 0, 5, 127], [128, 255, -0, 1.5, NaN, '5', 5n, undefined]],
    [Uint8Array, [0, 10, 255, 128], [256, -1, -0, 10.5, Infinity]],
    [Uint8ClampedArray, [0, 10, 255], [-1, 256, NaN]],
    [Int16Array, [-32768, -1, 300, 32767], [65535, 32768, -0]],
    [Uint16Array, [65535, 300, 10], [-1, 65536, 2570]],
    [Int32Array, [-2147483648, -1, 70000, 2147483647], [4294967295, 2147483648, 0.5]],
    [Uint32Array, [4294967295, 70000, 2147483648], [-1, 4294967296]],
    [Float16Array, [0, -0, 1.5, 65504, Infinity, NaN], [0.1, 65505, -Infinity]],
    [Float32Array, [0, -0, Math.fround(0.1), Infinity, -Infinity, NaN, 3e38], [0.1, 1e40, 3]],
    [Float64Array, [0, -0, 0.1, NaN, Infinity, 5e-324, -1.5], [0.30000000000000004, -5e-324]],
    [BigInt64Array, [-1n, 0n, 2n ** 63n - 1n, -(2n ** 63n)], [2n ** 63n, 5, -0]],
    [BigUint64Array, [2n ** 64n - 1n, 0n, 1n, 2n ** 63n], [-1n, 2n ** 64n, 1]],
];
const froms = [undefined, 0, 1, 5, 15, 16, 63, 64, 65, 200, 299, 300, 1000, -1, -2, -64, -299, -300, -1000, 2.5];
const windows = [[0, 300], [1, 300], [1, 17], [3, 67], [0, 0], [5, 6], [2, 130]];
const modes = ['indexOf', 'lastIndexOf', 'includes'];

function sweep(Kind, stored, probes) {
    const big = Kind === BigInt64Array || Kind === BigUint64Array;
    const backing = new Kind(300);
    backing.fill(big ? 42n : 42);
    stored.forEach((value, j) => {
        for (let p = 0; p < 300; p++) if ((p * 7 + j * 13) % 41 === 0) backing[p] = value;
    });
    const values = stored.concat(probes, [big ? 42n : 42]);
    let checked = 0;
    for (const [start, end] of windows) {
        const view = backing.subarray(start, end);
        for (const value of values) {
            for (const mode of modes) {
                for (let i = 0; i < froms.length; i++) {
                    const from = froms[i];
                    const got = search(view, value, from, mode);
                    const want = reference(view, value, from, mode);
                    check(Object.is(got, want), `${Kind.name}[${start}:${end}].${mode}(${String(value)}, ${from}): ${got} != ${want}`);
                    checked++;
                }
            }
        }
    }
    return checked;
}

let checked = 0;
for (let pass = 0; pass < 2; pass++) {
    for (const [Kind, stored, probes] of kinds) checked += sweep(Kind, stored, probes);
}

// A compiled search must leave views that went out of bounds or detached to the method.
function count(view) {
    let n = 0;
    for (let i = view.indexOf(7); i !== -1; i = view.indexOf(7, i + 1)) n++;
    return n;
}
const resizable = new ArrayBuffer(64, {maxByteLength: 128});
const fixed = new Uint8Array(resizable, 8, 32);
fixed.fill(7);
for (let i = 0; i < 20; i++) check(count(fixed) === 32, 'warm count');
resizable.resize(16);
let threw = false;
try { count(fixed); } catch (e) { threw = e instanceof TypeError; }
check(threw, 'out-of-bounds view throws');
resizable.resize(64);
fixed.fill(7);
check(count(fixed) === 32, 'back in bounds');
resizable.transfer();
threw = false;
try { count(fixed); } catch (e) { threw = e instanceof TypeError; }
check(threw, 'detached view throws');

// A search written through an alias between calls sees the store.
const words = new Int16Array(100);
const alias = new Uint8Array(words.buffer);
let seen = 0;
for (let i = 0; i < 100; i++) {
    alias[2 * i] = 9;
    seen += words.indexOf(9) === i ? 1 : 0;
    words[i] = 0;
}
check(seen === 100, 'aliased stores');

// STDOUT: typed array search ok
console.log(checked > 0 ? 'typed array search ok' : 'nothing checked');
