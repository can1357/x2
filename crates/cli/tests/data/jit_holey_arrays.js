// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_holey_arrays.js.out

// Arrays with holes read and written in loops hot enough to be compiled: lazily filled caches
// written from the tail (`blocks[i] ??= f(i)`), holes against present `undefined`s, reads past
// the length, `in`, a hole the prototype fills, an array whose last hole is filled (it turns
// dense) and one that `delete` makes holey again, and the bitmap words past the first 64 items.
// The expected output is node's.
"use strict";
const out = [];

function frame(n, data) {
    const blocks = [], leads = [];
    const blockAt = (i) => (blocks[i] ??= data[i]);
    const leadAt = (i) => {
        let lead = leads[i];
        if (lead === undefined) {
            lead = blockAt(i) > 3 ? 1 : 0;
            leads[i] = lead;
        }
        return lead;
    };
    let sum = 0;
    for (let i = n - 1; i >= 0; i -= 3) sum += blockAt(i) + leadAt(i);
    for (let i = 0; i < n; i++) sum += blockAt(i) + leadAt(i);
    return `${sum}:${blocks.length}:${leads.length}`;
}
const data = Array.from({ length: 200 }, (_, i) => i & 7);
let frames = "";
for (let round = 0; round < 20; round++) frames = frame(70 + round * 6, data);
out.push(`frames ${frames}`);

// Holes, present undefineds and reads past the end, by index and with `in`.
function census(array, n) {
    let holes = 0, undef = 0, values = 0, past = 0, owned = 0;
    for (let i = 0; i < n; i++) {
        const v = array[i];
        if (i in array) owned++;
        if (i >= array.length) past++;
        else if (!(i in array)) holes++;
        else if (v === undefined) undef++;
        else values += v;
    }
    return `${holes}/${undef}/${values}/${past}/${owned}`;
}
const sparse = [];
for (let i = 0; i < 150; i += 2) sparse[i] = i % 10 === 0 ? undefined : i;
sparse[149] = 1;
let rows = [];
for (let round = 0; round < 10; round++) rows.push(census(sparse, 160));
out.push(`census ${rows[9]} ${new Set(rows).size}`);

// The prototype answers for a hole, not for a present element.
function protoRead(array, n) {
    let s = "";
    for (let i = 0; i < n; i++) s += array[i] === undefined ? "." : array[i];
    return s;
}
const gappy = [1, , 3, , 5];
let before = "", during = "", after = "";
for (let round = 0; round < 10; round++) before = protoRead(gappy, 6);
Array.prototype[3] = "P";
for (let round = 0; round < 10; round++) during = protoRead(gappy, 6);
delete Array.prototype[3];
for (let round = 0; round < 10; round++) after = protoRead(gappy, 6);
out.push(`proto ${before} ${during} ${after}`);

// Writes into holes until none is left (the array turns dense), then a delete reopens one.
function fill(array, from, step) {
    let s = 0;
    for (let i = from; i < array.length; i += step) {
        if (array[i] === undefined) array[i] = i;
        s += array[i];
    }
    return s;
}
const filling = new Array(130);
const sums = [];
for (let step = 7; step >= 1; step--) sums.push(fill(filling, step - 1, step));
delete filling[65];
sums.push(fill(filling, 60, 1), 65 in filling);
filling.length = 70;
sums.push(fill(filling, 0, 1), filling.length);
out.push(`fill ${sums.join(",")}`);

// Overwriting present elements of a holey array and appending past its end.
function overwrite(array, rounds) {
    for (let r = 0; r < rounds; r++) {
        for (let i = 0; i < array.length; i++) if (i in array) array[i] = array[i] + 1;
        array[array.length] = r;
    }
    return `${array.length}:${array.filter(() => true).length}:${array.slice(0, 8).join("|")}`;
}
out.push(`overwrite ${overwrite([0, , 2, , 4, , , 7], 12)}`);

// A frozen holey array rejects stores in strict code; its holes stay holes.
function store(array, i, v) {
    try { array[i] = v; return "ok"; } catch (e) { return e.constructor.name; }
}
// So does a frozen dense one, for an append.
const open = [, 1, , 3], frozen = Object.freeze([, 1, , 3]);
const dense = [0, 1], sealed = Object.freeze([0, 1]);
const outcomes = {};
for (let n = 0; n < 60; n++) {
    const target = n < 40 ? open : frozen, packed = n < 40 ? dense : sealed;
    const key = `${store(target, 1, n)}/${store(target, 2, n)}/${store(packed, packed.length, n)}`;
    outcomes[key] = (outcomes[key] ?? 0) + 1;
}
out.push(`frozen ${JSON.stringify(outcomes)} ${0 in frozen} ${2 in frozen} ${frozen[1]} ${open[2]} ${sealed.length} ${dense.length}`);

console.log(out.join("\n"));
