// RUN: %tiers %s
// STDOUT: literal [0,0,0] ["x","x","x"] [null,null,null] [true,true,true] [1.5,1.5,1.5] [10n,10n,10n] [-7,-7,-7] [undefined,undefined,undefined] [undefined,undefined,undefined] [4,4,4] [5,5,5]
// STDOUT: argument [1,2,3,4] [1,2,3] true [0,1,2] true [undefined,undefined,undefined] [0,1] 0
// STDOUT: fresh false false
// STDOUT: holes [0,_,0] [1,_,3] [0,_,2]
// STDOUT: inherited [1,"p",3] [0,0,0]
// STDOUT: accessor [0,0,0] 1 [1,"g",3] 2
// STDOUT: other arrays [0,0] [1,2] false
// STDOUT: species true [7,7] true 2 0 0
// STDOUT: generic [0,0] ["a","b"] ["a","b"]
// STDOUT: callables [4,4,4] [4,4,4] [1,2,3] [1,NaN,NaN] [3,3,3] [1,1,1] 3
// STDOUT: large 100000 200000 99999 100000
// STDOUT: errors TypeError TypeError TypeError
// STDOUT: mutable [4,4,4,5] [4,4,4]

// `map` over an array without holes by a callback whose body returns a literal or one of
// its arguments fills the result without calls. Every case here must give node's answer:
// holes (also one the prototype fills, or an accessor element) and getters that must run,
// copies that must be distinct arrays, species constructors, generic receivers, and
// callables that are not plain functions. The cases run twice: first with callbacks whose
// code may not be compiled yet, then classified. The expected output is node's.
"use strict";

const show = (items) => {
    const parts = [];
    for (let i = 0; i < items.length; i++) {
        const x = items[i];
        parts.push(!(i in items) ? "_" : typeof x === "bigint" ? `${x}n` : typeof x === "string" ? JSON.stringify(x) : String(x));
    }
    return "[" + parts.join(",") + "]";
};

function cases(print) {
    const three = [1, 2, 3];
    print("literal", show(three.map(() => 0)), show(three.map(() => "x")), show(three.map(() => null)),
        show(three.map(() => true)), show(three.map(() => 1.5)), show(three.map(() => 10n)),
        show(three.map(() => -7)), show(three.map(() => undefined)), show(three.map(() => {})),
        show(three.map(function () { return 4; })), show(three.map((x) => 5)));

    const copy = three.map((x) => x);
    copy.push(4);
    const same = three.map((x, i, array) => array);
    print("argument", show(copy), show(three), copy !== three, show(three.map((_, i) => i)),
        same.every((x) => x === three), show(three.map((a, b, c, d) => d)),
        show([undefined, undefined].map((_, i) => i)), [].map(() => 0).length);

    const objects = three.map(() => ({}));
    print("fresh", objects[0] === objects[1], three.map(() => 0) === three.map(() => 0));

    // Holes stay holes; a hole the prototype fills is read.
    const holey = [1, , 3];
    print("holes", show(holey.map(() => 0)), show(holey.map((x) => x)), show(holey.map((_, i) => i)));
    Array.prototype[1] = "p";
    const filled = [show(holey.map((x) => x)), show(holey.map(() => 0))];
    delete Array.prototype[1];
    print("inherited", ...filled);

    // An accessor element runs its getter once per map, also under a literal callback.
    let reads = 0;
    const accessor = [1, 2, 3];
    Object.defineProperty(accessor, 1, { get() { reads++; return "g"; }, configurable: true });
    print("accessor", show(accessor.map(() => 0)), reads, show(accessor.map((x) => x)), reads);

    const frozen = Object.freeze([1, 2]);
    const expando = [1, 2];
    expando.tag = "t";
    print("other arrays", show(frozen.map(() => 0)), show(frozen.map((x) => x)), "tag" in expando.map((x) => x));

    class Items extends Array {}
    const derived = Items.from([1, 2]).map(() => 7);
    function Box(n) { this.n = n; }
    const species = [1, 2];
    species.constructor = { [Symbol.species]: Box };
    const boxed = species.map(() => 0);
    print("species", derived instanceof Items, show(derived), boxed instanceof Box, boxed.n, boxed[0], boxed[1]);

    print("generic", show(Array.prototype.map.call({ length: 2, 0: "a", 1: "b" }, () => 0)),
        show(Array.prototype.map.call({ length: 2, 0: "a", 1: "b" }, (x) => x)), show(Array.prototype.map.call("ab", (x) => x)));

    let k = 1;
    let calls = 0;
    const handler = { apply: (target, self, args) => target(...args) };
    print("callables", show(three.map((() => 4).bind(null))), show(three.map(new Proxy(() => 4, handler))),
        show(three.map(Number)), show(["1", "2", "3"].map(parseInt)), show(three.map(function () { return this.v; }, { v: 3 })),
        show(three.map(() => k)), (three.map(() => ++calls), calls));

    const ones = new Array(100000).fill(1).map(() => 2);
    const indexes = ones.map((_, i) => i);
    print("large", ones.length, ones.reduce((a, b) => a + b, 0), indexes[99999], indexes.map((x) => x).length);

    const errors = [];
    for (const run of [() => [1].map(4), () => [].map(), () => [1].map((x) => x.name.length)]) {
        try { run(); } catch (e) { errors.push(e.constructor.name); }
    }
    print("errors", ...errors);

    const grown = three.map(() => 4);
    grown.push(5);
    print("mutable", show(grown), show(three.map(() => 4)));
}

const cold = [];
const warm = [];
cases((...parts) => cold.push(parts.join(" ")));
cases((...parts) => warm.push(parts.join(" ")));
for (const [i, line] of warm.entries()) {
    console.log(line === cold[i] ? line : `${line} (first run: ${cold[i]})`);
}
