// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: node_buffer_function.out
// `Buffer` is Node's function over the internal `FastBuffer` class: callable with and
// without `new`, sharing `FastBuffer.prototype`; the expected output is node's.
"use strict";
const { Buffer } = require("node:buffer");

const a = Buffer(3), b = new Buffer("hi"), c = Buffer.from([1, 2]), d = Buffer.alloc(2, 7);
console.log(a.length, b.toString(), c[1], d[0], a instanceof Buffer, a instanceof Uint8Array, a.constructor === Buffer);
console.log(Object.getPrototypeOf(a) === Buffer.prototype, Object.getPrototypeOf(Buffer) === Uint8Array, typeof Buffer, Buffer.name, Buffer.length);
console.log(a.subarray(1) instanceof Buffer, a.subarray(1).constructor === Buffer, a.slice(1).constructor === Buffer, Buffer.isBuffer(c), Buffer.isBuffer(new Uint8Array(1)));
for (const name of ["from", "alloc", "allocUnsafe", "allocUnsafeSlow", "isBuffer", "isEncoding", "byteLength", "compare", "concat", "of", "poolSize"]) {
    const descriptor = Object.getOwnPropertyDescriptor(Buffer, name);
    console.log(name, typeof descriptor.value, descriptor.enumerable, descriptor.writable);
}
class Sub extends Buffer {}
const s = new Sub(4);
console.log(s instanceof Buffer, s instanceof Sub, s.length, s.constructor === Buffer);
try {
    Buffer(1, "utf8");
} catch (error) {
    console.log(error.code, error.message);
}
console.log(Buffer.of(1, 2, 3).toString("hex"), Buffer.of().length, Buffer.concat([b, c]).length, Buffer.byteLength("abc"));
console.log(String(Buffer.from("xyz")), Buffer.from(new Uint8Array([5, 6]).buffer, 1, 1)[0], Buffer.prototype.constructor === Buffer);
const prototype = Object.getOwnPropertyDescriptor(Buffer, "prototype");
console.log(prototype.writable, prototype.enumerable, prototype.configurable);
console.log(Buffer[Symbol.species] === Buffer, a.map((x) => x + 1) instanceof Buffer, Buffer.from("abc").filter((x) => x > 97).toString());
let total = 0;
for (let i = 0; i < 2000; i++) total += Buffer.alloc(i & 15).length + Buffer.from("ab").length;
console.log(total);
