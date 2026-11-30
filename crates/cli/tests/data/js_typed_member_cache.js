// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// Named reads and method loads on typed-array instances (exact, subclass, Buffer) stay
// right while each guard of a warmed site changes: an own property, a replaced method on
// a subclass or kind prototype, a replaced [[Prototype]], a getter on the kind prototype.
// STDOUT: length 4,4,4,4,4,4
// STDOUT: own 4,4,4,7,7,7
// STDOUT: subclass method 1,1,1,2,2,2
// STDOUT: kind method 3,3,3,9,9,9
// STDOUT: instance method 1,1,1,5,5,5
// STDOUT: setPrototypeOf 4,4,4,,,
// STDOUT: kind getter 8,8,8,-1,-1,-1
// STDOUT: buffer 3,3,3,hi,hi,hi
"use strict";
const { Buffer } = require("node:buffer");

function run(label, make, read, change) {
    const out = [];
    const value = make();
    for (let i = 0; i < 6; i++) {
        if (i === 3) change(value);
        out.push(read(value));
    }
    console.log(`${label} ${out.join(",")}`);
}

class Bytes extends Uint8Array {
    one() { return 1; }
}

const read = (value) => value.length;
run("length", () => new Bytes(4), read, () => {});
run("own", () => new Bytes(4), read, (value) => Object.defineProperty(value, "length", { value: 7 }));
run("subclass method", () => new Bytes(4), (value) => value.one(), () => { Bytes.prototype.one = () => 2; });
run("kind method", () => new Float32Array(3), (value) => value.at(-1) + 3, () => {
    Float32Array.prototype.at = function () { return 6; };
});
delete Float32Array.prototype.at;
class Words extends Uint16Array {
    one() { return 1; }
}
run("instance method", () => new Words(4), (value) => value.one(), (value) => { value.one = () => 5; });
run("setPrototypeOf", () => new Int16Array(4), (value) => value.length, (value) => Object.setPrototypeOf(value, {}));
run("kind getter", () => new Uint16Array(4), (value) => value.byteLength, () => {
    Object.defineProperty(Uint16Array.prototype, "byteLength", { get() { return -1; }, configurable: true });
});
run("buffer", () => Buffer.from("abc"), (value) => value.toString().length, () => {
    Buffer.prototype.toString = function () { return { length: "hi" }; };
});
