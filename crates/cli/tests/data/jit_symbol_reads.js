// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_symbol_reads.js.out

// `obj[symbol]` reads in loops hot enough to be compiled, on plain objects and class instances
// whose symbol-keyed own data lives in a dict table: hits, then a symbol deleted, replaced by
// an accessor, shadowed on the prototype, read through another symbol or another receiver
// kind, and the global object. The expected output is node's.
"use strict";
const out = [];
const kCache = Symbol("cache");
const kOther = Symbol("other");

function plain(i) {
    const o = { id: i, name: `n${i}`, a: 1, b: 2 };
    for (let k = 0; k < 12; k++) o[Symbol(`pad${k}`)] = k;
    o[kCache] = { v: i };
    return o;
}
class Holder {
    constructor(i) {
        this.id = i;
        for (let k = 0; k < 12; k++) this[Symbol(`pad${k}`)] = k;
        this[kCache] = { v: i * 10 };
    }
}
const objects = [];
for (let i = 0; i < 12; i++) objects.push(plain(i), new Holder(i));

function sum(list, key) {
    let s = 0;
    for (const o of list) {
        const c = o[key];
        s += c === undefined ? -1 : typeof c === "object" ? c.v : c;
    }
    return s;
}
const sums = [];
for (let round = 0; round < 60; round++) {
    if (round === 20) delete objects[4][kCache];
    if (round === 25) Object.defineProperty(objects[6], kCache, { get() { return { v: 1000 }; }, configurable: true });
    if (round === 30) objects[8][kCache] = 7;
    if (round === 35) Object.defineProperty(objects[9], kCache, { get() { return { v: 2000 }; }, configurable: true });
    if (round === 40) Object.prototype[kOther] = 3;
    sums.push(sum(objects, round % 10 === 9 ? kOther : kCache));
}
delete Object.prototype[kOther];
out.push(sums.join(","));
globalThis[kCache] = { v: 5 };
let g = 0;
for (let i = 0; i < 50; i++) g += globalThis[kCache].v + (i === 30 ? (globalThis[kCache] = { v: 6 }).v : 0);
out.push(`global ${g}`);
console.log(out.join("\n"));
