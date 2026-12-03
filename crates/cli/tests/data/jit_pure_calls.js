// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: folds s 0 Array40=0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0 undefined
// STDOUT: folds one s 0 Array1=5 undefined
// STDOUT: folds none s -1 0 0
// STDOUT: folds own species s 0 undefined40=0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0,1,2,0 undefined
// STDOUT: bare 7 0 0
// STDOUT: bare one 5 5 5
// STDOUT: bare none TypeError
// STDOUT: folds holes s 1 Array4=,1,2, undefined 7 2 2
// STDOUT: flats Array5=1,1,1,1,1 Array6=1,2,3,4,5,6 Array5=0,1,2,3,4 25 Array5=,,,,
// STDOUT: flats hole Array3=1,1,1 Array4=1,2,3,4 Array3=0,1,2 9 Array3=,,
// STDOUT: flats proxy Array3=1,1,1 Array4=1,7,8,4 Array3=0,1,2 9 Array3=,,
// STDOUT: flats own species Box0 Box0 Box0 undefined Box0
// STDOUT: flats holes Array2=1,1 Array2=1,3 Array2=0,2 4 Array2=,
// STDOUT: flats prototype species Box0 Box0 Box0 undefined Box0
// STDOUT: froms Array12=1,1,1,1,1,1,1,1,1,1,1,1 Array12=0,1,2,0,1,2,0,1,2,0,1,2 Array12=0,1,2,3,4,5,6,7,8,9,10,11 Array12=,,,,,,,,,,,
// STDOUT: froms holes Array3=1,1,1 Array3=1,,3 Array3=0,1,2 Array3=,,
// STDOUT: froms array-like Array5=1,1,1,1,1 Array5=,,,, Array5=0,1,2,3,4 Array5=,,,,
// STDOUT: froms elements Array3=1,1,1 Array3=,b, Array3=0,1,2 Array3=,,
// STDOUT: froms string Array3=1,1,1 Array3=a,b,c Array3=0,1,2 Array3=,,
// STDOUT: froms set Array2=1,1 Array2=4,5 Array2=0,1 Array2=,
// STDOUT: froms iterable Array1=1 Array1=i Array1=0 Array1=
// STDOUT: froms subclass Sub4=1,1,1,1 Sub4=0,1,2,0 Sub4=0,1,2,3 Sub4=,,,
// STDOUT: froms iterator Array1=1 Array1=replaced Array1=0 Array1=
// STDOUT: froms object iterator Array1=1 Array1=object Array1=0 Array1=
// STDOUT: typed Int8Array14=0,1,2,0,1,2,0,1,2,0,1,2,0,1 Int8Array9=1,2,1,2,1,2,1,2,1 Int8Array14=0,1,2,0,1,2,0,1,2,0,1,2,0,1 true false 1 1 1 13 1 0
// STDOUT: typed float Float64Array5=0.5,0,2,NaN,1 Float64Array3=0.5,2,1 Float64Array5=0.5,0,2,NaN,1 true false 0 0 1 4 1 0
// STDOUT: typed empty Uint8Array0= Uint8Array0= Uint8Array0= false true undefined -1 undefined -1 0 -1
// STDOUT: typed bigint BigInt64Array3=0,1,2 BigInt64Array2=1,2 BigInt64Array3=0,1,2 true false 1 1 2 2 2 0
// STDOUT: typed own species Uint8Array3=1,0,2 Uint8Array2=1,2 Uint8Array3=1,0,2 true false 0 0 2 2 2 0
// STDOUT: typed resizable Int8Array4=3,3,3,3 Int8Array4=3,3,3,3 Int8Array4=3,3,3,3 true true 3 0 3 3 3 0
// STDOUT: typed out of bounds TypeError
// STDOUT: numbers Uint16Array2=3,3 Uint16Array2=0,1 9
// STDOUT: numbers empty TypeError
// STDOUT: numbers bigint TypeError
// STDOUT: polymorphic 2670 2670 4140

// Traces answer `reduce`, `reduceRight`, `flatMap`, `Array.from(source, f)` and the typed
// array methods whose callbacks have pure bodies without calling them, under guards. The
// first call of each function records its loop; each later call enters that trace after
// changing what one guard or helper check covers: the array's length (none, one element),
// holes, nested arrays with holes or behind a proxy, an own or inherited `constructor`
// (species), a source with holes, an array-like object, an iterable one, a replaced array
// iterator, a subclass receiver, another typed array kind, a typed array with its own
// species or out of bounds, and a callback that is not pure at the same call. Errors raise from inside the traces.
// The expected output is node's.
"use strict";

function Box(n) { this.n = n; }
const rows = (n = 40) => Array.from({ length: n }, (_, i) => i % 3);
const show = (x) => {
    if (x instanceof Box) return `Box${x.n}`;
    if (typeof x !== "object" || x === null) return String(x);
    return `${x.constructor.name}${x.length}=${Array.prototype.join.call(x, ",")}`;
};
// Not `map` or `for`-`of`, which would see a replaced species or iterator.
const shows = (results) => {
    let text = "";
    for (let i = 0; i < results.length; i++) text += ` ${show(results[i])}`;
    return text.slice(1);
};
const attempt = (f) => {
    try { return f(); } catch (error) { return error.constructor.name; }
};

function folds(array, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        line = shows([
            array.reduce((acc) => acc, "s"), array.reduceRight((acc, x, i) => i, -1),
            array.reduceRight((acc, x, i, all) => all, 0), array.reduce((acc, x, i, all, extra) => extra, 0),
        ]);
    }
    return line;
}

function bare(array, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        line = shows([array.reduce(() => 7), array.reduce((acc, x) => x), array.reduceRight((acc) => acc)]);
    }
    return line;
}

function flats(array, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        line = shows([
            array.flatMap(() => 1), array.flatMap((x) => x), array.flatMap((x, i) => i),
            array.flatMap((x, i, all) => all).length, array.flatMap(() => undefined),
        ]);
    }
    return line;
}

function froms(ctor, source, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        line = shows([
            ctor.from(source, () => 1), ctor.from(source, (x) => x), ctor.from(source, (x, i) => i),
            ctor.from(source, (x, i, none) => none, null),
        ]);
    }
    return line;
}

function typed(array, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        array.forEach(() => 0);
        line = shows([
            array.map((x) => x), array.filter((x) => x), array.filter(() => true), array.some((x) => x),
            array.every((x) => x), array.find((x, i) => i), array.findIndex((x) => x), array.findLast(() => true),
            array.findLastIndex((x) => x), array.reduce((acc, x) => x, 0), array.reduceRight((acc, x, i) => i, -1),
        ]);
    }
    return line;
}

function numbers(array, rounds) {
    let line = "";
    for (let round = 0; round < rounds; round++) {
        line = shows([array.map(() => 3), array.map((x, i) => i), array.reduce(() => 9)]);
    }
    return line;
}

function polymorphic(array, bytes, callback, rounds) {
    let total = 0;
    for (let round = 0; round < rounds; round++) {
        total += array.reduce(callback, 0) + array.flatMap(callback).length + Array.from(array, callback).length;
        total += bytes.map(callback).length + bytes.reduce(callback, 0);
    }
    return total;
}

console.log("folds", folds(rows(), 30));
console.log("folds one", folds([5], 30));
console.log("folds none", folds([], 30));
const ownFold = rows();
ownFold.constructor = { [Symbol.species]: Box };
console.log("folds own species", folds(ownFold, 30));
console.log("bare", bare(rows(), 30));
console.log("bare one", bare([5], 30));
console.log("bare none", attempt(() => bare([], 30)));
console.log("folds holes", folds([, 1, 2, ,], 30), bare([, 1, 2, ,], 30));

console.log("flats", flats([1, [2, 3], 4, [], [5, [6]]], 30));
console.log("flats hole", flats([1, [2, , 3], 4], 30));
console.log("flats proxy", flats([1, new Proxy([7, 8], {}), 4], 30));
const ownFlat = [1, [2], 3];
ownFlat.constructor = { [Symbol.species]: Box };
console.log("flats own species", flats(ownFlat, 30));
console.log("flats holes", flats([1, , [3], ,], 30));
Array.prototype.constructor = { [Symbol.species]: Box };
console.log("flats prototype species", flats([1, [2], 3], 30));
Array.prototype.constructor = Array;

console.log("froms", froms(Array, rows(12), 30));
console.log("froms holes", froms(Array, [1, , 3], 30));
console.log("froms array-like", froms(Array, { length: 5.7 }, 30));
console.log("froms elements", froms(Array, { length: 3, 1: "b" }, 30));
console.log("froms string", froms(Array, "abc", 30));
console.log("froms set", froms(Array, new Set([4, 5]), 30));
console.log("froms iterable", froms(Array, { length: 2, *[Symbol.iterator]() { yield "i"; } }, 30));
class Sub extends Array {}
console.log("froms subclass", froms(Sub, rows(4), 30));
const values = Array.prototype[Symbol.iterator];
Array.prototype[Symbol.iterator] = function* () { yield "replaced"; };
console.log("froms iterator", froms(Array, rows(4), 30));
Array.prototype[Symbol.iterator] = values;
Object.prototype[Symbol.iterator] = function* () { yield "object"; };
console.log("froms object iterator", froms(Array, { length: 3 }, 30));
delete Object.prototype[Symbol.iterator];

console.log("typed", typed(new Int8Array([0, 1, 2, 0, 1, 2, 0, 1, 2, 0, 1, 2, 0, 1]), 30));
console.log("typed float", typed(new Float64Array([0.5, -0, 2, NaN, 1]), 30));
console.log("typed empty", typed(new Uint8Array(0), 30));
console.log("typed bigint", typed(new BigInt64Array([0n, 1n, 2n]), 30));
const ownTyped = new Int16Array([1, 0, 2]);
ownTyped.constructor = { [Symbol.species]: Uint8Array };
console.log("typed own species", typed(ownTyped, 30));
const resizable = new ArrayBuffer(8, { maxByteLength: 16 });
const view = new Int8Array(resizable, 4, 4).fill(3);
console.log("typed resizable", typed(view, 30));
resizable.resize(6);
console.log("typed out of bounds", attempt(() => typed(view, 30)));
console.log("numbers", numbers(new Uint16Array([4, 5]), 30));
console.log("numbers empty", attempt(() => numbers(new Float32Array(0), 30)));
console.log("numbers bigint", attempt(() => numbers(new BigUint64Array([4n]), 30)));

let calls = 0;
const counting = (x) => { calls++; return x; };
console.log("polymorphic", polymorphic(rows(), new Int8Array(9).fill(2), (x) => x, 30),
    polymorphic(rows(), new Int8Array(9).fill(2), counting, 30), calls);
