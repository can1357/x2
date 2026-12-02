// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// Loops that step their counter before testing it against a limit equal to an array's
// length, then index with the tested value (`while (d < n && a[d] === b[d]) d++`), and `===`
// / `==` of one object on both sides next to the values that are not equal to themselves or
// equal without being the same.
function prefix(a, b) {
    const n = Math.min(a.length, b.length);
    let d = 0;
    while (d < n && a[d] === b[d]) d++;
    return d;
}
function prefixLoose(a, b) {
    const n = Math.min(a.length, b.length);
    let d = 0;
    while (d < n && a[d] == b[d]) d++;
    return d;
}
const objs = Array.from({ length: 300 }, (_, i) => ({ i }));
const copy = objs.slice();
const longer = [...objs, { i: 300 }];
let total = 0;
for (let r = 0; r < 40; r++) total += prefix(objs, copy) + prefix(objs, longer) + prefix(longer, objs);
console.log("objects", total);
const ints = Array.from({ length: 300 }, (_, i) => i * 3);
let ints2 = ints.slice();
total = 0;
for (let r = 0; r < 40; r++) total += prefix(ints, ints2) + prefixLoose(ints, ints2);
console.log("ints", total);
// Diverging at a later index each round, and at the end of the shorter one.
total = 0;
for (let r = 0; r < 40; r++) {
    const other = copy.slice();
    other[(r * 7) % 300] = { i: -1 };
    total += prefix(objs, other) + prefix(objs, copy.slice(0, 250 + r));
}
console.log("diverging", total);
// One object on both sides, then values `===` treats otherwise: NaN, equal strings built
// apart, BigInts of one value, a Symbol, -0 and +0.
const cell = { v: 1 };
const sym = Symbol("s");
const mixed = [cell, NaN, "ab", 10n ** 20n, sym, -0, cell, undefined, null];
const twins = [cell, NaN, ["a", "b"].join(""), 10n ** 20n, sym, 0, { v: 1 }, undefined, null];
const seen = [];
for (let r = 0; r < 60; r++) {
    const row = [];
    for (let k = 0; k < mixed.length; k++) row.push(mixed[k] === twins[k] ? 1 : 0, mixed[k] == twins[k] ? 1 : 0, mixed[k] === mixed[k] ? 1 : 0);
    seen.push(row.join(""));
}
console.log("same", new Set(seen).size, seen[0]);
