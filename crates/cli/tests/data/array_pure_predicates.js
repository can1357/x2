// RUN: %tiers %s
// STDOUT: some/every 0 FT TT TT TT TT TT TT TT 0,1,1,2,2,2,2,10 undefined
// STDOUT: some/every 1 FT FF FF FF FF FF FF FF 0,0,0,0,0,0,0,0 undefined
// STDOUT: some/every 2 FT FF FF FF FF FF FF FF 0,0,0,0,0,0,0,0 undefined
// STDOUT: some/every 3 FT FF TT TF TT FF TF TF 0,0,1,1,2,0,1,4 undefined
// STDOUT: some/every 4 FT FF FF TF TF TF TF TF 0,0,0,1,1,1,1,9 undefined
// STDOUT: some/every 5 FT TT TT TT TT TT TT TT 0,1,1,2,2,2,2,10 undefined
// STDOUT: some/every 6 FT FF FF FF FF FF FF FF 0,0,0,0,0,0,0,0 undefined
// STDOUT: some/every 7 FT TT TT TT TT TT TT TT 0,1,1,2,2,2,2,10 undefined
// STDOUT: filter [1n,"0",[],{},"a"] [0,0,0n,1n,"0",[],{},null,undefined,"","a"] true 12 [NaN,0,0] 0
// STDOUT: holes [1,3] [1,0,3] false true false true
// STDOUT: inherited [1,"p",0,3] true true
// STDOUT: getters 1 2 true 3 true 4 5
// STDOUT: species true [1,2] true 0 1 2
// STDOUT: generic ["a","b"] true false ["a","b"]
// STDOUT: callables [1,2] [1,2] [1,2] true true [1,2,3] 3
// STDOUT: large false true 99999 99999 0
// STDOUT: errors TypeError TypeError TypeError TypeError TypeError
// STDOUT: mutable [1,2,5] [1,2]

// `filter`, `forEach`, `some` and `every` over an array without holes by a callback whose body
// returns a literal or one of its arguments answer without calls. Every case here must give
// node's answer: each such callback over arrays of mixed truth values, holes (also one the
// prototype fills, or an accessor element) whose reads and getters must run, species
// constructors, generic receivers, and callables that are not plain functions. The cases run
// twice: first with callbacks whose code may not be compiled yet, then classified. The
// expected output is node's.
"use strict";

const show = (items) => {
    const parts = [];
    for (let i = 0; i < items.length; i++) {
        const x = items[i];
        parts.push(!(i in items) ? "_" : typeof x === "bigint" ? `${x}n` : typeof x === "string" ? JSON.stringify(x)
            : Array.isArray(x) ? "[]" : typeof x === "object" && x !== null ? "{}" : String(x));
    }
    return "[" + parts.join(",") + "]";
};

function cases(print) {
    const pure = [() => true, () => 0, () => "", (x) => x, (_, i) => i, (x, i, a) => a, (a, b, c, d) => d,
        function () { return 1; }];
    const arrays = [[], [0], [1], [0, 1], [1, 2], [0, 0], ["", "a"], [NaN, 0, -0, 0n, 1n, "0", [], {}, null, undefined]];
    for (const [n, callback] of pure.entries()) {
        const row = arrays.map((array) => `${array.some(callback) ? "T" : "F"}${array.every(callback) ? "T" : "F"}`);
        print("some/every", n, row.join(" "), arrays.map((array) => array.filter(callback).length).join(","),
            String(arrays[7].forEach(callback)));
    }
    const mixed = [NaN, 0, -0, 0n, 1n, "0", [], {}, null, undefined, "", "a"];
    const kept = mixed.filter((x) => x);
    const copy = mixed.filter(() => 1);
    print("filter", show(kept), show(mixed.filter((_, i) => i)), copy !== mixed, copy.length,
        show(mixed.filter((x, i, a) => a).slice(0, 3)), mixed.filter(() => null).length);

    // Holes are skipped; a hole the prototype fills is visited and read.
    const holey = [1, , 0, 3];
    print("holes", show(holey.filter((x) => x)), show(holey.filter(() => true)), holey.some((x) => x === undefined),
        [, , ].every(() => false), [, 0].some((x) => x), [, 1].every((x) => x));
    Array.prototype[1] = "p";
    const inherited = [show(holey.filter(() => true)), holey.every((x) => x !== undefined), [0, , 0].some((x) => x)];
    delete Array.prototype[1];
    print("inherited", ...inherited);

    // A getter, on an element or on the prototype for a hole, runs once per visit.
    let reads = 0;
    const accessor = [1, 2, 3];
    Object.defineProperty(accessor, 1, { get() { reads++; return 0; }, configurable: true });
    const visits = [];
    accessor.forEach(() => 0);
    visits.push(reads);
    accessor.filter(() => true);
    visits.push(reads);
    visits.push(accessor.some((x) => x === 0), reads);
    visits.push(accessor.every(() => 1), reads);
    Object.defineProperty(Array.prototype, "1", { get() { reads++; return "q"; }, configurable: true });
    [5, , 6].forEach(() => 0);
    visits.push(reads);
    delete Array.prototype[1];
    print("getters", ...visits);

    class Items extends Array {}
    const derived = Items.from([0, 1, 2]).filter((x) => x);
    function Box(n) { this.n = n; }
    const species = [0, 1, 2];
    species.constructor = { [Symbol.species]: Box };
    const boxed = species.filter((x) => x);
    print("species", derived instanceof Items, show(derived), boxed instanceof Box, boxed.n, boxed[0], boxed[1]);

    const like = { length: 3, 0: 0, 1: "a", 2: "b" };
    print("generic", show(Array.prototype.filter.call(like, (x) => x)), Array.prototype.some.call(like, (x) => x),
        Array.prototype.every.call(like, (x) => x), show(Array.prototype.filter.call("ab", () => true)));

    let calls = 0;
    const handler = { apply: (target, self, args) => target(...args) };
    print("callables", show([0, 1, 2].filter(Boolean)), show([0, 1, 2].filter(((x) => x).bind(null))),
        show([0, 1, 2].filter(new Proxy((x) => x, handler))), [0, 1].some(Number), [1, 2].every(String),
        show([1, 2, 3].filter(function () { return this.keep; }, { keep: true })),
        ([1, 2, 3].forEach(() => { calls++; }), calls));

    const zeros = new Array(100000).fill(0);
    const ramp = Array.from({ length: 100000 }, (_, i) => i);
    print("large", zeros.some((x) => x), zeros.every(() => 1), ramp.filter((x) => x).length,
        ramp.filter((_, i) => i).length, zeros.filter((x) => x).length);

    const errors = [];
    for (const run of [() => [].forEach(4), () => [].filter(null), () => [1].some(), () => [].every({}),
        () => [1].filter((x) => x.a.b)]) {
        try { run(); } catch (e) { errors.push(e.constructor.name); }
    }
    print("errors", ...errors);

    const grown = [1, 2].filter(() => true);
    grown.push(5);
    print("mutable", show(grown), show([1, 2].filter(() => true)));
}

const cold = [];
const warm = [];
cases((...parts) => cold.push(parts.join(" ")));
cases((...parts) => warm.push(parts.join(" ")));
for (const [i, line] of warm.entries()) {
    console.log(line === cold[i] ? line : `${line} (first run: ${cold[i]})`);
}
