// RUN: %tiers %s
// STDOUT: find 0 undefined/-1/undefined/-1 0/0/0/0 1/0/1/0 0/0/1/1 1/0/0/1 0/0/0/2 ""/0/""/3 NaN/0/null/8
// STDOUT: find 1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1
// STDOUT: find 2 undefined/-1/undefined/-1 0/0/0/0 1/0/1/0 0/0/1/1 1/0/0/1 0/0/0/2 ""/0/""/3 NaN/0/null/8
// STDOUT: find 3 undefined/-1/undefined/-1 undefined/-1/undefined/-1 1/0/1/0 1/1/1/1 1/0/1/0 undefined/-1/undefined/-1 "a"/1/"b"/2 1n/4/{}/7
// STDOUT: find 4 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 1/1/1/1 0/1/0/1 0/1/0/2 "a"/1/""/3 0/1/null/8
// STDOUT: find 5 undefined/-1/undefined/-1 0/0/0/0 1/0/1/0 0/0/1/1 1/0/0/1 0/0/0/2 ""/0/""/3 NaN/0/null/8
// STDOUT: find 6 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1
// STDOUT: find 7 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1 undefined/-1/undefined/-1
// STDOUT: holes 0 1 2 2 0 5
// STDOUT: inherited "p" 1 2
// STDOUT: getters 7 1 2 1 -1 2 -1 3
// STDOUT: generic "a" 2 1 3 3 0 4
// STDOUT: callables 1 1 3 0 1 3
// STDOUT: large 9 77777 77777 99999 1
// STDOUT: errors TypeError TypeError TypeError TypeError TypeError

// `find`, `findIndex`, `findLast` and `findLastIndex` over an array without holes by a callback
// whose body returns a literal or one of its arguments answer without calls. Every case here
// must give node's answer: each such callback over arrays of mixed truth values, holes (which
// these methods visit, reading through the prototype), getters that must run, generic and
// typed-array receivers, and callables that are not plain functions. The cases run twice:
// first with callbacks whose code may not be compiled yet, then classified. The expected
// output is node's.
"use strict";

const shown = (x) => typeof x === "bigint" ? `${x}n` : typeof x === "string" ? JSON.stringify(x)
    : Array.isArray(x) ? "[]" : typeof x === "object" && x !== null ? "{}" : String(x);

function cases(print) {
    const pure = [() => true, () => 0, () => "x", (x) => x, (_, i) => i, (x, i, a) => a, (a, b, c, d) => d,
        function () { return null; }];
    const arrays = [[], [0], [1], [0, 1], [1, 0], [0, 0, 0], ["", "a", "b", ""], [NaN, 0, -0, 0n, 1n, "0", [], {}, null]];
    for (const [n, callback] of pure.entries()) {
        const row = arrays.map((array) => [array.find(callback), array.findIndex(callback), array.findLast(callback),
            array.findLastIndex(callback)].map((x, i) => i % 2 ? x : shown(x)).join("/"));
        print("find", n, row.join(" "));
    }

    // Holes are visited and read through the prototype.
    const holey = [0, , 2];
    print("holes", shown(holey.find(() => true)), holey.findIndex((x) => x === undefined), shown(holey.findLast((x) => x)),
        holey.findLastIndex((_, i) => i), [, , ].findIndex(() => true), shown([, 5].find((x) => x)));
    Array.prototype[1] = "p";
    const inherited = [shown(holey.find((x) => x)), holey.findIndex((x) => x), shown(holey.findLast(() => 1))];
    delete Array.prototype[1];
    print("inherited", ...inherited);

    // A getter runs once per visit: on an element, or on the prototype for a hole.
    let reads = 0;
    const accessor = [0, 1, 2];
    Object.defineProperty(accessor, 1, { get() { reads++; return 7; }, configurable: true });
    const visits = [shown(accessor.find((x) => x)), reads, accessor.findLastIndex(() => true), reads,
        accessor.findIndex(() => false), reads];
    Object.defineProperty(Array.prototype, "1", { get() { reads++; return "q"; }, configurable: true });
    visits.push([0, , 0].findIndex(() => false), reads);
    delete Array.prototype[1];
    print("getters", ...visits);

    const like = { length: 3, 0: 0, 1: "a", 2: "b" };
    const typed = new Int8Array([0, 3, 0, 4]);
    print("generic", shown(Array.prototype.find.call(like, (x) => x)), Array.prototype.findLastIndex.call(like, (x) => x),
        Array.prototype.findIndex.call("ab", (_, i) => i), shown(typed.find((x) => x)), typed.findLastIndex((x) => x),
        typed.findIndex(() => true), shown(typed.findLast((_, i) => i)));

    let calls = 0;
    const handler = { apply: (target, self, args) => target(...args) };
    print("callables", shown([0, 1, 2].find(Boolean)), [0, 1, 2].findIndex(((x) => x).bind(null)),
        shown([0, 3, 0].findLast(new Proxy((x) => x, handler))), [1, 2].findIndex(Number),
        shown([1, 2, 3].find(function () { return this.hit; }, { hit: true })),
        ([1, 2, 3].findIndex(() => { calls++; return false; }), calls));

    const zeros = new Array(100000).fill(0);
    zeros[77777] = 9;
    print("large", zeros.find((x) => x), zeros.findIndex((x) => x), zeros.findLastIndex((x) => x),
        zeros.findLastIndex(() => true), zeros.findIndex((_, i) => i));

    const errors = [];
    for (const run of [() => [].find(4), () => [].findIndex(null), () => [1].findLast(), () => [].findLastIndex({}),
        () => [1].find((x) => x.a.b)]) {
        try { run(); } catch (e) { errors.push(e.constructor.name); }
    }
    print("errors", ...errors);
}

const cold = [];
const warm = [];
cases((...parts) => cold.push(parts.join(" ")));
cases((...parts) => warm.push(parts.join(" ")));
for (const [i, line] of warm.entries()) {
    console.log(line === cold[i] ? line : `${line} (first run: ${cold[i]})`);
}
