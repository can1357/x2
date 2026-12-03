// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: dense  Array40/40=1111111111111111111111111111111111111111 Array40/40=0123456789101112131415161718192021222324252627282930313233343536373839 Array26/26=12121212121212121212121212 1 1 0 38 true false
// STDOUT: typed  Int8Array40/40=1111111111111111111111111111111111111111 Int8Array40/40=0123456789101112131415161718192021222324252627282930313233343536373839 Int8Array40/40=1111111111111111111111111111111111111111 1 0 1 39 true true
// STDOUT: longer  Array43/43=1111111111111111111111111111111111111111111 Array43/43=0123456789101112131415161718192021222324252627282930313233343536373839404142 Array27/27=121212121212121212121212125 1 1 0 40 true false
// STDOUT: own species  Box40 Box40 Box0 1 1 0 38 true false
// STDOUT: prototype species  Box40 Box40 Box0 1 1 0 38 true false
// STDOUT: polymorphic 2010 2010 3660
// STDOUT: hole  Array40/39=111111111111111111111111111111111111111 Array40/39=012345689101112131415161718192021222324252627282930313233343536373839 Array25/25=1212212121212121212121212 1 1 0 38 true false
// STDOUT: getter  Array40/40=1111111111111111111111111111111111111111 Array40/40=0123456789101112131415161718192021222324252627282930313233343536373839 Array26/26=12125212121212121212121212 1 1 0 38 true false 120

// Traces answer window methods (`forEach`, `map`, `filter`, `some`, `every`, `find*`) whose
// callbacks have pure bodies without calling them, under guards. The first call of `sweep`
// and `polymorphic` records their loops; each later call enters those traces after breaking
// one guard outside them: a typed array (another native), a longer array, an own
// `constructor` and a replaced `Array.prototype.constructor` (species), a hole, a prototype
// getter filling it, and a callback that is not pure at the same call. The expected output
// is node's.
"use strict";

function Box(n) { this.n = n; }
const rows = () => Array.from({ length: 40 }, (_, i) => i % 3);
const show = (x) => {
    if (x instanceof Box) return `Box${x.n}`;
    if (typeof x !== "object" || x === null) return String(x);
    return `${x.constructor.name}${x.length}/${Object.keys(x).length}=${Array.prototype.join.call(x, "")}`;
};

function sweep(array, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        array.forEach(() => 0);
        const mapped = array.map(() => 1), indexes = array.map((_, i) => i), kept = array.filter((x) => x);
        const found = array.find((x, i) => i), at = array.findIndex((x) => x), last = array.findLast(() => true);
        const lastAt = array.findLastIndex((x) => x), some = array.some((x) => x), every = array.every((x) => x);
        line = "";
        for (const result of [mapped, indexes, kept, found, at, last, lastAt, some, every]) line += ` ${show(result)}`;
    }
    return line;
}

function polymorphic(array, callback, rounds) {
    let total = 0;
    for (let round = 0; round < rounds; round++) {
        total += array.filter(callback).length + array.findIndex(callback) + array.map(callback).length;
        array.forEach(callback);
    }
    return total;
}

console.log("dense", sweep(rows(), 30));
console.log("typed", sweep(new Int8Array(40).fill(1), 30));
const longer = rows();
longer.push(5, 0, 0);
console.log("longer", sweep(longer, 30));

const owned = rows();
owned.constructor = { [Symbol.species]: Box };
console.log("own species", sweep(owned, 30));
Array.prototype.constructor = { [Symbol.species]: Box };
console.log("prototype species", sweep(rows(), 30));
Array.prototype.constructor = Array;

let calls = 0;
const counting = (x) => { calls++; return x; };
console.log("polymorphic", polymorphic(rows(), (x) => x, 30), polymorphic(rows(), counting, 30), calls);

// Last: an accessor on `Array.prototype` leaves no species proof for later traces.
const holey = rows();
delete holey[7];
console.log("hole", sweep(holey, 30));
let reads = 0;
Object.defineProperty(Array.prototype, "7", { get() { reads++; return 5; }, configurable: true });
console.log("getter", sweep(holey, 30), reads);
delete Array.prototype[7];
