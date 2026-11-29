// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_typed_math.out

// Natives with typed entries (ADR 0184) called from hot loops on boundary values: the
// `Math` functions on doubles and `Atomics.load`. Plain JS, so Bun runs it too.

function fmt(x) {
    return Object.is(x, -0) ? "-0" : String(x);
}

const numbers = [
    0, -0, 1, -1, 0.5, -0.5, 2, 10, 2147483647, -2147483648, 2147483648, 4294967295,
    4294967296, 70368744177663, -70368744177664, 2 ** 53, -(2 ** 60), 1e300, -1e-300,
    NaN, Infinity, -Infinity, Math.PI, 1.0000001,
];

// Each function on every value, many rounds, so the loop is compiled with the values the
// trace meets in turn; the last round is printed.
function unary(name, f) {
    const out = [];
    for (let round = 0; round < 60; round++) {
        for (let k = 0; k < numbers.length; k++) {
            const r = f(numbers[k]);
            if (round === 59) out.push(fmt(r));
        }
    }
    console.log(name, out.join(" "));
}

unary("tan", x => Math.tan(x));
unary("atan", x => Math.atan(x));
unary("sinh", x => Math.sinh(x));
unary("tanh", x => Math.tanh(x));
unary("exp", x => Math.exp(x));
unary("log", x => Math.log(x));
unary("log2", x => Math.log2(x));
unary("log10", x => Math.log10(x));
unary("log1p", x => Math.log1p(x));
unary("atan2y", x => Math.atan2(x, -0));
unary("atan2x", x => Math.atan2(-1, x));

// A loop the trace keeps on doubles: one typed call per iteration.
function sum(n) {
    let t = 0;
    for (let i = 0; i < n; i++) t += Math.atan2(i, 7) + Math.log(i + 1);
    return t;
}
console.log("sum", fmt(sum(20000)));

// `at` with int, fractional, negative, NaN and out-of-range indices, on several kinds.
const arrays = [
    ["Float64Array", new Float64Array([1.5, -0, NaN, 2 ** 60])],
    ["Int8Array", new Int8Array([-128, 127, 0, 5])],
    ["Uint32Array", new Uint32Array([4294967295, 1, 2, 3])],
    ["Float32Array", new Float32Array([0.1, 16777217, -1, 1e39])],
    ["BigInt64Array", new BigInt64Array([-(2n ** 63n), 5n, 0n, 7n])],
];
const indices = [0, 1, 2, 3, 4, -1, -4, -5, 1.5, -1.5, NaN, -0, 2 ** 53, -Infinity, Infinity];
for (const [name, array] of arrays) {
    const out = [];
    for (let round = 0; round < 60; round++) {
        for (let k = 0; k < indices.length; k++) {
            const r = array.at(indices[k]);
            if (round === 59) out.push(typeof r === "bigint" ? `${r}n` : fmt(r));
        }
    }
    console.log(name, out.join(" "));
}

// `Atomics.load` reads the array's current memory: a store between two loads is seen.
const cells = new Int32Array([7, -2147483648, 2147483647, 0]);
const wide = new BigInt64Array([-(2n ** 63n), 5n]);
function loads(n) {
    let t = 0;
    let big = 0n;
    for (let i = 0; i < n; i++) {
        t += Atomics.load(cells, i & 3);
        cells[0] = i;
        t += Atomics.load(cells, 0);
        big += Atomics.load(wide, 1);
    }
    return `${t} ${big}`;
}
console.log("loads", loads(20000));
const outOfRange = [];
for (const index of [4, -1, 1.5, NaN, 2 ** 53, -0]) {
    try {
        outOfRange.push(fmt(Atomics.load(cells, index)));
    } catch (e) {
        outOfRange.push(e.name);
    }
}
console.log("load indices", outOfRange.join(" "));

// A detached buffer: `at` and `Atomics.load` throw a TypeError.
const detached = new Int32Array(new ArrayBuffer(16));
let caught = 0;
for (let i = 0; i < 200; i++) {
    if (i === 150) structuredClone(detached.buffer, { transfer: [detached.buffer] });
    try {
        detached.at(0);
    } catch (e) {
        if (e instanceof TypeError) caught++;
    }
    try {
        Atomics.load(detached, 0);
    } catch (e) {
        if (e instanceof TypeError) caught++;
    }
}
console.log("detached", caught);
