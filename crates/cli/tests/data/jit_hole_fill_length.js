// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_hole_fill_length.js.out

// Holes filled in loops hot enough to be compiled, down to the last one (after which the array
// has no holes), across bitmap words, with holes left behind and reopened; and `length`
// stores that truncate, grow with holes, are invalid or meet a frozen array or one with named
// properties, at sites that saw ordinary truncations first. The expected output is node's.
"use strict";
const out = [];
const show = (a) => {
    let s = "";
    for (let i = 0; i < a.length; i++) s += i in a ? (a[i] === undefined ? "u" : String(a[i] % 10)) : ".";
    return `${a.length}:${s}`;
};

// Fill every hole of a tail-first cache, in strides that leave holes for the next pass.
function fillFrom(array, from, step) {
    let filled = 0;
    for (let i = from; i >= 0; i -= step) {
        if (!(i in array)) {
            array[i] = i;
            filled++;
        }
    }
    return filled;
}
for (const n of [5, 64, 65, 130]) {
    const array = [];
    array[n - 1] = undefined;
    const counts = [];
    for (let step = 5; step >= 1; step--) counts.push(fillFrom(array, n - 2, step));
    out.push(`fill ${n} ${counts.join(",")} ${show(array)} ${Object.keys(array).length}`);
    // Dense now: one more delete reopens a hole that the next pass fills.
    delete array[n >> 1];
    out.push(`reopen ${fillFrom(array, n - 1, 1)} ${(n >> 1) in array} ${show(array).length}`);
}

// Overwrites of present undefineds and fills of holes interleaved, in one hot loop.
const mixed = [, undefined, , undefined, , undefined, , undefined, , undefined];
for (let round = 0; round < 6; round++) {
    for (let i = round % 2; i < mixed.length; i += 2) mixed[i] = round * 10 + i;
}
out.push(`mixed ${show(mixed)} ${mixed.join("|")}`);

// `length` stores.
function setLength(array, n) {
    try { array.length = n; return `ok ${array.length}`; } catch (e) { return e.constructor.name; }
}
const results = [];
const work = [1, 2, 3, 4, 5, 6, 7, 8];
for (let i = 0; i < 40; i++) {
    work.push(i, i + 1);
    results.push(setLength(work, 8 - (i % 4)));
    while (work.length < 8) work.push(-1);
}
out.push(`truncate ${new Set(results).size} ${show(work)}`);
const grown = [1, 2];
for (let i = 0; i < 10; i++) setLength(grown, 2 + i);
out.push(`grow ${show(grown)} ${3 in grown}`);
const named = [1, 2, 3, 4];
named.tag = "t";
const frozen = Object.freeze([1, 2, 3, 4]);
const odd = [];
for (const [target, n] of [[named, 2], [frozen, 2], [frozen, 4], [work, -1], [work, 2 ** 32], [work, 1.5], [work, 2 ** 32 - 1], [work, 3]]) {
    odd.push(setLength(target, n));
}
out.push(`odd ${odd.join(",")} ${show(named)} ${named.tag} ${show(frozen)} ${work.length}`);
// A site trained on truncations, then given an array with an element descriptor.
const described = [1, 2, 3, 4];
Object.defineProperty(described, 3, { value: 4, writable: true, enumerable: true, configurable: false });
const site = [];
for (let i = 0; i < 20; i++) {
    const a = i < 15 ? [1, 2, 3, 4] : described;
    site.push(setLength(a, 1));
}
out.push(`described ${site.slice(13).join(",")} ${show(described)}`);

console.log(out.join("\n"));
