// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --hot-func=20 --hot-loop=300 %s
// RUN: --jit=on --baseline=on --hot-func=20 --hot-loop=300 %s
// RUN: --jit=on --baseline=off --hot-func=20 --hot-loop=300 --deopt-stress %s
// STDOUT-FILE: jit_loop_callee_inline.js.out

// Callees with loops of their own (a cache check that returns before its loop, as a reactive
// `refresh` does) called from hot loops after they have entry traces: inlined along the early
// return, and correct when a later call takes the loop, throws from inside it, runs a
// `try/finally` around a nested callee with a loop, or recurses. The expected output is node's.
"use strict";
const out = [];

class Node {
    constructor(id) { this.id = id; this.clean = true; this.value = id; this.sources = [1, 2, 3]; this.reads = 0; }
    refresh() {
        if (this.clean) return;
        let sum = 0;
        for (const source of this.sources) {
            if (source < 0) throw new RangeError(`bad source ${source}`);
            sum += source;
        }
        this.value = this.id * 100 + sum;
        this.clean = true;
    }
    read() {
        this.refresh();
        this.reads++;
        return this.value;
    }
}

let depth = 0;
function guarded(node) {
    depth++;
    try {
        return node.read();
    } finally {
        depth--;
    }
}

// The same callee, its loop reached only through recursion past an early return.
function total(list, from) {
    if (from >= list.length) return 0;
    let sum = 0;
    for (let i = from; i < list.length && i < from + 2; i++) sum += list[i];
    return sum + total(list, from + 2);
}

const nodes = Array.from({ length: 16 }, (_, i) => new Node(i));
// Cold calls first: the callees get entry traces before any loop trace inlines them.
for (const node of nodes) { node.read(); guarded(node); total([1, 2, 3], 0); }
for (const node of nodes) { node.clean = false; node.read(); }
for (let k = 0; k < 18; k++) for (const node of nodes) node.refresh();

function sweep(round) {
    let sum = 0;
    for (const node of nodes) {
        sum += guarded(node);
        // Now and then a node goes stale (its loop runs), or one of its sources throws.
        if ((node.id + round) % 7 === 0) node.clean = false;
        if (round === 40 && node.id === 3) { node.sources = [1, -1]; node.clean = false; }
        if (round === 41 && node.id === 3) node.sources = [5];
    }
    return sum;
}
const sums = [];
for (let round = 0; round < 80; round++) {
    try {
        sums.push(sweep(round));
    } catch (error) {
        sums.push(`${error.constructor.name}:${error.message}:${depth}`);
        depth = 0;
    }
}
out.push(sums.slice(0, 10).join(","), sums.slice(38, 46).join(","), sums.slice(-3).join(","));
out.push(nodes.map((node) => node.reads).join(","));
let t = 0;
const list = Array.from({ length: 9 }, (_, i) => i);
for (let i = 0; i < 500; i++) t += total(list, i % 3);
out.push(`total ${t} depth ${depth}`);
console.log(out.join("\n"));
