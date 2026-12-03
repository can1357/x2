// RUN: %tiers %s
// STDOUT: typed scan 0 false/true/undefined/-1/undefined/-1/0/undefined true/true/0/0/0/0/1/undefined true/true/1/0/1/0/1/undefined true/true/0/0/1/1/2/undefined true/true/1/0/0/1/2/undefined true/true/0/0/0/2/3/undefined true/true/NaN/0/0.5/2/3/undefined true/true/0n/0/2n/1/2/undefined
// STDOUT: typed scan 1 false/true/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined
// STDOUT: typed scan 2 false/true/undefined/-1/undefined/-1/0/undefined true/true/0/0/0/0/1/undefined true/true/1/0/1/0/1/undefined true/true/0/0/1/1/2/undefined true/true/1/0/0/1/2/undefined true/true/0/0/0/2/3/undefined true/true/NaN/0/0.5/2/3/undefined true/true/0n/0/2n/1/2/undefined
// STDOUT: typed scan 3 false/true/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined true/true/1/0/1/0/1/undefined true/false/1/1/1/1/1/undefined true/false/1/0/1/0/1/undefined false/false/undefined/-1/undefined/-1/0/undefined true/false/0.5/2/0.5/2/1/undefined true/false/2n/1/2n/1/1/undefined
// STDOUT: typed scan 4 false/true/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined true/false/1/1/1/1/1/undefined true/false/0/1/0/1/1/undefined true/false/0/1/0/2/2/undefined true/false/-0/1/0.5/2/2/undefined true/false/2n/1/2n/1/1/undefined
// STDOUT: typed scan 5 false/true/undefined/-1/undefined/-1/0/undefined true/true/0/0/0/0/1/undefined true/true/1/0/1/0/1/undefined true/true/0/0/1/1/2/undefined true/true/1/0/0/1/2/undefined true/true/0/0/0/2/3/undefined true/true/NaN/0/0.5/2/3/undefined true/true/0n/0/2n/1/2/undefined
// STDOUT: typed scan 6 false/true/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined false/false/undefined/-1/undefined/-1/0/undefined
// STDOUT: typed map Int8Array[9,9,9] Int8Array[5,5,5] Int8Array[44,44,44] Int8Array[1,1,1] Int8Array[5,0,7] true Int8Array[0,1,2] Int8Array[0,0,0] Float64Array[0,0] Float64Array[NaN,NaN]
// STDOUT: typed convert Int8Array[2,2,2] 3 BigInt64Array[1n,1n] TypeError TypeError TypeError BigInt64Array[] BigUint64Array[3n]
// STDOUT: typed store BigInt64Array[3n,3n] Int8Array[0,0] Float32Array[0.10000000149011612,0.10000000149011612] Uint8ClampedArray[255,255,255] Uint8ClampedArray[2,2] Uint8ClampedArray[0,0] Float64Array[NaN,NaN] Uint16Array[7,8]
// STDOUT: typed overlap Int8Array[1,1,1,1] Int8Array[2,3,4,4] Int8Array[1,2,0,0] Int8Array[5,5,5,5]
// STDOUT: typed filter Int8Array[1,2,3] Int8Array[5,0,7] Int8Array[0,7] Int8Array[] true
// STDOUT: typed species Bytes[3,3] Float64Array[1.5,1.5] Bytes[4] Float64Array[4]
// STDOUT: typed detached TypeError TypeError TypeError TypeError TypeError
// STDOUT: typed fold 5 9 1 TypeError Int8Array[3,1,2] Float64Array[2,1]
// STDOUT: flatMap Array[1,2,3] Array[1,2,[3]] Array[5,5] Array["ab","ab"] Array[0,2] Array[[1],[2],[1],[2]] Array[undefined,undefined] Array[]
// STDOUT: flatMap traps Array[1,2,3] 3 Items[4,4] TypeError
// STDOUT: holes Array[0,0,0] Array[7,"p",9] true true "p" undefined Array[7,"p",9] 7 Array[1,_,3] Array[0,_,0]
// STDOUT: fold 7 1 1 1 Array[3,1,2] Array[3,1,2] TypeError
// STDOUT: collections undefined undefined undefined TypeError
// STDOUT: replace a-b- b a1c undefined bb a!b aXbX
// STDOUT: callables Int8Array[0,1] Int8Array[2] true Array[1,2] 3
// STDOUT: large true true 77777 99999 1 200000 100000

// Every builtin that takes a callback answers a callback whose body returns a literal or one
// of its arguments without calling it: typed-array methods, `flatMap`, array methods over
// holes, `reduce`, `sort`, collection `forEach` and functional `replace`. Every case here must
// give node's answer: conversions of the results into typed elements (with their errors and
// the `valueOf` they run), species constructors, detached buffers, flattening and the proxy
// traps it runs, prototype getters for holes, and callables that are not plain functions.
// The cases run twice: first with callbacks whose code may not be compiled yet, then
// classified. The expected output is node's.
"use strict";

const shown = (x) => typeof x === "bigint" ? `${x}n` : typeof x === "string" ? JSON.stringify(x)
    : Array.isArray(x) ? `[${x.map(shown).join(",")}]` : typeof x === "object" && x !== null ? "{}" : Object.is(x, -0) ? "-0" : String(x);
const list = (items) => {
    const parts = [];
    for (let i = 0; i < items.length; i++) parts.push(i in items ? shown(items[i]) : "_");
    return `${items.constructor.name}[${parts.join(",")}]`;
};
const error = (run) => { try { return shown(run()); } catch (e) { return e.constructor.name; } };

function cases(print) {
    const pure = [() => true, () => 0, () => "x", (x) => x, (_, i) => i, (x, i, a) => a, (a, b, c, d) => d];
    const typed = [new Int8Array(0), new Int8Array([0]), new Int8Array([1]), new Uint8Array([0, 1]), new Int16Array([1, 0]),
        new Float64Array([0, 0, 0]), new Float64Array([NaN, -0, 0.5]), new BigInt64Array([0n, 2n])];
    for (const [n, callback] of pure.entries()) {
        const row = typed.map((ta) => [ta.some(callback), ta.every(callback), ta.find(callback), ta.findIndex(callback),
            ta.findLast(callback), ta.findLastIndex(callback), ta.filter(callback).length, ta.forEach(callback)]
            .map(shown).join("/"));
        print("typed scan", n, row.join(" "));
    }

    const small = new Int8Array([5, 0, 7]);
    print("typed map", list(small.map(() => 9)), list(small.map(() => "5")), list(small.map(() => 300)),
        list(small.map(() => 1.5)), list(small.map((x) => x)), small.map((x) => x) !== small, list(small.map((_, i) => i)),
        list(small.map((x, i, a) => a)), list(new Float64Array(2).map(() => null)), list(new Float64Array(2).map(() => undefined)));
    let conversions = 0;
    const counted = new Int8Array(3);
    counted.valueOf = () => { conversions++; return 2; };
    print("typed convert", list(counted.map((x, i, a) => a)), conversions,
        list(new BigInt64Array(2).map(() => 1n)), error(() => new BigInt64Array(2).map(() => 1)),
        error(() => new BigInt64Array(2).map((_, i) => i)), error(() => new Int8Array(2).map(() => 1n)),
        list(new BigInt64Array(0).map(() => 1)), list(new BigUint64Array([3n, 0n]).filter((x) => x)));
    print("typed store", list(new BigInt64Array(2).map(() => "3")), list(new Int8Array(2).map(() => "x")),
        list(new Float32Array(2).map(() => 0.1)), list(new Uint8ClampedArray(3).map(() => 300)),
        list(new Uint8ClampedArray(2).map(() => 1.5)), list(new Uint8ClampedArray(2).map(() => -5)),
        list(new Float64Array([1, 2]).map((a, b, c, d) => d)), list(new Uint16Array([7, 8]).map((x) => x)));
    // A species view over the source's own buffer, ahead of it and behind it, and a species
    // constructor that shrinks the source.
    const shared = new ArrayBuffer(4);
    const ahead = new Int8Array(shared, 0, 3);
    new Int8Array(shared).set([1, 2, 3, 4]);
    ahead.constructor = { [Symbol.species]: function (n) { return new Int8Array(shared, 1, n); } };
    ahead.map((x) => x);
    const afterAhead = list(new Int8Array(shared));
    const behind = new Int8Array(shared, 1, 3);
    new Int8Array(shared).set([1, 2, 3, 4]);
    behind.constructor = { [Symbol.species]: function (n) { return new Int8Array(shared, 0, n); } };
    behind.map((x) => x);
    const resizable = new ArrayBuffer(4, { maxByteLength: 8 });
    const shrinking = new Int8Array(resizable);
    shrinking.set([1, 2, 3, 4]);
    shrinking.constructor = { [Symbol.species]: function (n) { resizable.resize(2); return new Int8Array(n); } };
    const shrunk = list(shrinking.map((x) => x));
    resizable.resize(4);
    shrinking.set([1, 2, 3, 4]);
    print("typed overlap", afterAhead, list(new Int8Array(shared)), shrunk, list(shrinking.map(() => 5)));
    print("typed filter", list(new Int8Array([0, 1, 2, 0, 3]).filter((x) => x)), list(small.filter(() => true)),
        list(small.filter((_, i) => i)), list(small.filter(() => 0)), small.filter(() => 1) !== small);

    class Bytes extends Int8Array {}
    class Wide extends Int8Array { static get [Symbol.species]() { return Float64Array; } }
    print("typed species", list(new Bytes(2).map(() => 3)), list(new Wide(2).map(() => 1.5)),
        list(Bytes.from([0, 4]).filter((x) => x)), list(new Wide([0, 4]).filter((x) => x)));

    const buffer = new ArrayBuffer(4);
    const view = new Int8Array(buffer);
    buffer.transfer();
    print("typed detached", ...[() => view.forEach(() => 0), () => view.map(() => 1), () => view.some(() => true),
        () => view.filter((x) => x), () => view.find(() => true)].map(error));

    print("typed fold", new Int8Array([1, 2]).reduce(() => 5), new Int8Array([1, 2]).reduce((a) => a, 9),
        new Int8Array([1, 2]).reduceRight((a, b) => b), error(() => new Int8Array(0).reduce(() => 5)),
        list(new Int8Array([3, 1, 2]).sort(() => 0)), list(new Float64Array([2, 1]).sort((a, b) => 0)));

    print("flatMap", list([[1, 2], [3]].flatMap((x) => x)), list([1, [2], [[3]]].flatMap((x) => x)),
        list([1, 2].flatMap(() => 5)), list([1, 2].flatMap(() => "ab")), list([1, , 3].flatMap((_, i) => i)),
        list([[1], [2]].flatMap((x, i, a) => a)), list([1, 2].flatMap((a, b, c, d) => d)), list([].flatMap(() => 1)));
    let gets = 0;
    const traps = new Proxy([1, 2], { get(target, key, receiver) { gets++; return Reflect.get(target, key, receiver); } });
    class Items extends Array {}
    print("flatMap traps", list([traps, 3].flatMap((x) => x)), gets, list(Items.from([1, 2]).flatMap(() => 4)),
        error(() => [1].flatMap(4)));

    // Holes: the element methods read them through the prototype and still skip the calls.
    let reads = 0;
    Object.defineProperty(Array.prototype, "1", { get() { reads++; return "p"; }, configurable: true });
    const holey = [7, , 9];
    const results = [holey.map(() => 0), holey.filter((x) => x), holey.some((x) => x === "p"), holey.every(() => 1),
        holey.find((_, i) => i), holey.forEach(() => 0), holey.flatMap((x) => x)];
    delete Array.prototype[1];
    print("holes", ...results.map((x) => Array.isArray(x) ? list(x) : shown(x)), reads, list([1, , 3].map((x) => x)),
        list([1, , 3].map(() => 0)));

    print("fold", [1, 2, 3].reduce(() => 7), [1, 2, 3].reduce((a) => a), [1, 2, 3].reduceRight((a, b) => b),
        [1, 2].reduce((a, b, i) => i, 0), list([3, 1, 2].sort(() => 0)), list([3, 1, 2].toSorted((a, b) => 0)),
        error(() => [].reduce(() => 1)));

    const map = new Map([[1, "a"], [2, "b"]]);
    const set = new Set(["x", "y"]);
    print("collections", String(map.forEach(() => 0)), String(set.forEach((v) => v)), String(map.forEach((v, k, m) => m)),
        error(() => map.forEach(5)));

    print("replace", "aXbX".replace(/X/g, () => "-"), "ab".replace(/(a)(b)/, (m, p1, p2) => p2),
        "abc".replace(/b/, (m, offset) => offset), "x".replace(/x/, () => {}), "aa".replaceAll("a", () => "b"),
        "ab".replace(/(?<g>a)/, (m, p1, off, s, groups) => groups.g + "!"), "aXbX".replace(/X/g, (m) => m));

    let calls = 0;
    const handler = { apply: (target, self, args) => target(...args) };
    print("callables", list(new Int8Array([0, 1]).map(Boolean)), list(new Int8Array([0, 2]).filter(((x) => x).bind(null))),
        new Int8Array([0, 3]).some(new Proxy((x) => x, handler)), list([[1], 2].flatMap(Number)),
        (new Int8Array(3).forEach(() => { calls++; }), calls));

    const zeros = new Float64Array(100000);
    zeros[77777] = 5;
    print("large", zeros.some((x) => x), zeros.every(() => 1), zeros.findIndex((x) => x), zeros.findLastIndex(() => true),
        zeros.filter((x) => x).length, zeros.map(() => 2).reduce((a, b) => a + b), new Array(100000).fill([1]).flatMap((x) => x).length);
}

const cold = [];
const warm = [];
cases((...parts) => cold.push(parts.join(" ")));
cases((...parts) => warm.push(parts.join(" ")));
for (const [i, line] of warm.entries()) {
    console.log(line === cold[i] ? line : `${line} (first run: ${cold[i]})`);
}
