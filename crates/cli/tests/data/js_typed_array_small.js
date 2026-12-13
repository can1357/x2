// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// Small typed arrays (at most 32 bytes, kept inside the array object until their buffer is
// requested) behave as any other: one stable `buffer`, aliasing views, detaching transfers.
// STDOUT: identity true true 16 16
// STDOUT: alias 7,9,0,0 7 9
// STDOUT: subarray 1,2 5 5,2
// STDOUT: dataview 258 1,2
// STDOUT: transfer 0 0 true 4 1,2,3,4
// STDOUT: after transfer undefined 0
// STDOUT: slice 1,2 9,2
// STDOUT: clone 1,2,3 false
// STDOUT: buffer 3 abc true true
// STDOUT: kinds 2 8 16 32 32 40
// STDOUT: hot 13000
"use strict";
const { Buffer } = require("node:buffer");

const a = new Uint8Array(16);
const b1 = a.buffer;
console.log("identity", b1 === a.buffer, b1 instanceof ArrayBuffer, b1.byteLength, a.byteLength);

const c = new Uint8Array(4);
const view = new Uint8Array(c.buffer);
view[0] = 7;
c[1] = 9;
console.log("alias", Array.from(view).join(","), c[0], view[1]);

const d = Uint8Array.of(1, 2, 3, 4);
const sub = d.subarray(0, 2);
d[0] = 5;
sub[1] = 2;
console.log("subarray", Array.from(Uint8Array.of(1, 2)).join(","), sub[0], Array.from(d.subarray(0, 2)).join(","));

const e = new Uint8Array([1, 2]);
const dv = new DataView(e.buffer);
console.log("dataview", dv.getUint16(0), Array.from(e).join(","));

const f = new Uint8Array([1, 2, 3, 4]);
const moved = f.buffer.transfer();
console.log("transfer", f.length, f.byteLength, f.buffer.detached, moved.byteLength, Array.from(new Uint8Array(moved)).join(","));
console.log("after transfer", f[0], f.byteOffset);

const g = new Uint8Array([1, 2]);
const copy = g.slice();
copy[0] = 9;
console.log("slice", Array.from(g).join(","), Array.from(copy).join(","));

const h = new Uint8Array([1, 2, 3]);
const cloned = structuredClone(h);
console.log("clone", Array.from(cloned).join(","), cloned.buffer === h.buffer);

const buf = Buffer.from("abc");
console.log("buffer", buf.length, buf.toString(), buf.buffer.byteLength >= 3, Buffer.isBuffer(buf));

console.log("kinds", new Int16Array(1).byteLength, new Float64Array(1).byteLength, new BigInt64Array(2).byteLength,
    new Float32Array(8).byteLength, new Uint32Array(8).buffer.byteLength, new Float64Array(5).byteLength);

let total = 0;
for (let i = 0; i < 1000; i++) {
    const small = new Uint8Array(8);
    small[i & 7] = 13;
    total += small[i & 7];
}
console.log("hot", total);
