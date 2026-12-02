// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_typed_length_kinds.js.out

// `length` of empty views (which a trace reads through `js_typed_len`) of every element
// kind, BigInt kinds included, mixed at one hot site with nonempty ones and with views over
// a buffer that later shrinks. The expected output is node's.
const kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array,
    Float32Array, Float64Array, BigInt64Array, BigUint64Array];
const views = [];
for (const Kind of kinds) {
    const backing = new Kind(8);
    views.push(new Kind(0), backing.subarray(3, 3), backing.subarray(1, 5), backing);
}
function lengths(list) {
    let s = 0;
    for (let i = 0; i < list.length; i++) s += list[i].length * (i + 1);
    return s;
}
const out = [];
for (let round = 0; round < 40; round++) out.push(lengths(views));
const resizable = new ArrayBuffer(64, { maxByteLength: 64 });
const tracking = [new BigInt64Array(resizable), new Float64Array(resizable), new Int8Array(resizable, 8)];
const sizes = [];
for (let round = 0; round < 40; round++) {
    if (round === 20) resizable.resize(8);
    if (round === 30) resizable.resize(0);
    sizes.push(lengths(tracking));
}
console.log(new Set(out).size, out[0], sizes.join(","));
