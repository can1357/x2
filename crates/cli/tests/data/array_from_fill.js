// RUN: %tiers %s
// STDOUT: literal [4,4,4,4,4] ["x","x","x"] [null,null] [true,true] [false,false] [1.5,1.5] [10n,10n] [-7,-7] true
// STDOUT: undefined undefined [undefined,undefined] [undefined,undefined] [undefined,undefined] true
// STDOUT: function [4,4,4] [7,7] [4,4]
// STDOUT: argument [0,1,2,3] [0,1,2] [undefined,undefined] [undefined,undefined]
// STDOUT: no mapper [undefined,undefined,undefined] 0,1,2
// STDOUT: lengths 0 0 0 3 2 2
// STDOUT: large 100000 100000 99999 4999950000
// STDOUT: fresh false false false
// STDOUT: own [undefined,"b",undefined] ["g",undefined] get0 [4,4]
// STDOUT: inherited [undefined,"p",undefined] [4,4,4] [undefined,undefined,undefined]
// STDOUT: getter 1 [4,4,4] 0 [4,4,4]
// STDOUT: length getter ["late",undefined] ["v"] [undefined,undefined]
// STDOUT: keys [undefined,undefined] [undefined,undefined]
// STDOUT: callables [4,4] [4,4] [NaN,NaN] ["undefined","undefined"] [3,3] [1,1] 3
// STDOUT: iterables [5,7] [0,0] [1,2] ["a","b"]
// STDOUT: subclass true true [7,7]
// STDOUT: errors TypeError TypeError TypeError
// STDOUT: mutable [4,4,5] [4,4]

// `Array.from` over an array-like without elements (`{length: n}`) with a callback whose body
// returns a literal or one of its arguments fills the result without reads or calls. Every
// case here must give node's answer: an element the source or Object.prototype has (also one
// `length` adds), getters that must run, results that must be distinct objects, and
// callables that are not plain functions. Callbacks adding elements mid-loop are in
// js_array_callbacks/from_array_like.js. The cases run twice: first with callbacks whose code
// may not be compiled yet, then classified. The expected output is node's.
"use strict";

const show = (items) => "[" + items.map((x) => typeof x === "bigint" ? `${x}n` : typeof x === "string" ? JSON.stringify(x) : String(x)).join(",") + "]";

function cases(print) {
    print("literal", show(Array.from({ length: 5 }, () => 4)), show(Array.from({ length: 3 }, () => "x")),
        show(Array.from({ length: 2 }, () => null)), show(Array.from({ length: 2 }, () => true)),
        show(Array.from({ length: 2 }, () => false)), show(Array.from({ length: 2 }, () => 1.5)),
        show(Array.from({ length: 2 }, () => 10n)), show(Array.from({ length: 2 }, () => -7)),
        Array.from({ length: 2 }, () => -0).every((x) => Object.is(x, -0)));
    const blank = Array.from({ length: 2 }, () => {});
    print("undefined", typeof blank[0], show(Array.from({ length: 2 }, () => undefined)), show(blank),
        show(Array.from({ length: 2 }, () => void 0)), 1 in blank);
    print("function", show(Array.from({ length: 3 }, function () { return 4; })),
        show(Array.from({ length: 2 }, (x) => 7)), show(Array.from({ length: 2 }, (a, b, c) => 4)));
    print("argument", show(Array.from({ length: 4 }, (_, i) => i)), show(Array.from({ length: 3 }, function (_, i) { return i; })),
        show(Array.from({ length: 2 }, (x) => x)), show(Array.from({ length: 2 }, (a, b, c) => c)));
    const none = Array.from({ length: 3 });
    print("no mapper", show(none), Object.keys(none).join(","));
    print("lengths", Array.from({ length: 0 }, () => 4).length, Array.from({ length: -1 }, () => 4).length,
        Array.from({ length: NaN }).length, Array.from({ length: "3" }, (_, i) => i).length,
        Array.from({ length: 2.7 }, () => 4).length, Array.from({ length: { valueOf: () => 2 } }).length);
    const ones = Array.from({ length: 100000 }, () => 1);
    const indexes = Array.from({ length: 100000 }, (_, i) => i);
    print("large", ones.length, ones.reduce((a, b) => a + b, 0), indexes[99999], indexes.reduce((a, b) => a + b, 0));
    const objects = Array.from({ length: 2 }, () => ({}));
    const arrays = Array.from({ length: 2 }, () => []);
    print("fresh", objects[0] === objects[1], arrays[0] === arrays[1], Array.from({ length: 1 }, () => 4) === Array.from({ length: 1 }, () => 4));

    // Own index properties are read: data, and a getter that must run.
    const log = [];
    const getter = { length: 2, get 0() { log.push("get0"); return "g"; } };
    print("own", show(Array.from({ length: 3, 1: "b" }, (x) => x)), show(Array.from(getter, (x) => x)), log.join(","),
        show(Array.from({ length: 2, 0: "a" }, () => 4)));

    // An index Object.prototype holds, then deletes again.
    Object.prototype[1] = "p";
    const inherited = [show(Array.from({ length: 3 })), show(Array.from({ length: 3 }, () => 4))];
    delete Object.prototype[1];
    print("inherited", ...inherited, show(Array.from({ length: 3 }, (x) => x)));

    // An inherited getter runs once per read, also under a literal callback.
    let reads = 0;
    Object.defineProperty(Object.prototype, "2", { get() { reads++; return "r"; }, configurable: true });
    const read = show(Array.from({ length: 3 }, () => 4));
    const before = reads;
    delete Object.prototype[2];
    print("getter", before, read, reads - before, show(Array.from({ length: 3 }, () => 4)));

    // `length`'s getter or `valueOf` adds an index before the first read.
    const late = Array.from({ get length() { Object.prototype[0] = "late"; return 2; } }, (x) => x);
    delete Object.prototype[0];
    const coerced = {};
    coerced.length = { valueOf() { coerced[0] = "v"; return 1; } };
    print("length getter", show(late), show(Array.from(coerced)), show(Array.from({ length: 2 }, (x) => x)));

    // A symbol key, an object without Object.prototype.
    const bare = Object.create(null);
    bare.length = 2;
    print("keys", show(Array.from({ length: 2, [Symbol("s")]: 1 }, (x) => x)), show(Array.from(bare, (x) => x)));

    // Callables that are not plain functions, a receiver, a captured binding, a counting callback.
    let k = 1;
    let calls = 0;
    const handler = { apply: (target, self, args) => target(...args) };
    print("callables", show(Array.from({ length: 2 }, (() => 4).bind(null))),
        show(Array.from({ length: 2 }, new Proxy(() => 4, handler))), show(Array.from({ length: 2 }, Number)),
        show(Array.from({ length: 2 }, String)), show(Array.from({ length: 2 }, function () { return this.v; }, { v: 3 })),
        show(Array.from({ length: 2 }, () => k)), (Array.from({ length: 3 }, () => ++calls), calls));

    print("iterables", show(Array.from([5, 6], (v, i) => v + i)), show(Array.from("ab", () => 0)),
        show(Array.from(new Set([1, 2]), (x) => x)), show(Array.from("ab")));

    class Items extends Array {}
    const derived = Items.from({ length: 2 }, () => 7);
    print("subclass", derived instanceof Items, Array.isArray(derived), show(derived));

    const errors = [];
    for (const run of [() => Array.from({ length: 2 }, 4), () => Array.from(null), () => Array.from({ length: 1 }, (x) => x.name)]) {
        try { run(); } catch (e) { errors.push(e.constructor.name); }
    }
    print("errors", ...errors);

    const grown = Array.from({ length: 2 }, () => 4);
    grown.push(5);
    print("mutable", show(grown), show(Array.from({ length: 2 }, () => 4)));
}

const cold = [];
const warm = [];
cases((...parts) => cold.push(parts.join(" ")));
cases((...parts) => warm.push(parts.join(" ")));
for (const [i, line] of warm.entries()) {
    console.log(line === cold[i] ? line : `${line} (first run: ${cold[i]})`);
}
