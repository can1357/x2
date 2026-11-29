// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 --deopt-stress %s
// STDOUT: roundAdd 938695400.9099426 9.25,NaN,0,1,NaN,4.510000228881836,Infinity,Infinity,0,0,0.25,Infinity
// STDOUT: clampStep 105553116266496,0,0,NaN,NaN,140737488355327,-12,5.5
// STDOUT: shape 5,1,1,Infinity,Infinity,Infinity,1.4142135623730951,9 true,false,false,true
// STDOUT: aliased 124 129

// The numeric tails of small inlined functions (`if (c) return a; ...; return b;`, nested
// ternaries, `Math.fround`, `Infinity`) record every return and merge them with SELECT; a
// path the recording cannot convert (`rounded === Infinity`) stays behind a guard. Each loop
// runs a stable phase long enough to compile, then values that take every other return,
// NaN and -0 operands, int overflow and the guarded paths.

"use strict";

const f32 = Math.fround;

function show(x) { return Object.is(x, -0) ? '-0' : String(x); }

// squareAdd's shape: early return, a diamond, a guarded rare path, a nested ternary and a
// final fround comparison.
function roundAdd(x, add) {
    const p = x * x, sum = p + add, rounded = f32(sum);
    if (sum === rounded) return rounded;
    const residual = p >= add ? add - (sum - p) : p - (sum - add);
    if (residual === 0) return rounded;
    if (rounded === Infinity) {
        return sum === 2 ** 128 - 2 ** 103 && residual < 0 ? 2 ** 128 - 2 ** 104 : rounded;
    }
    if (rounded < sum ? residual <= 0 : residual >= 0) return rounded;
    const other = sum + (sum - rounded);
    return other === f32(other) ? other : rounded;
}

function roundAll(xs, adds) {
    let h = 0;
    const out = [];
    for (let i = 0; i < xs.length; i++) {
        const r = roundAdd(xs[i], adds[i]);
        out.push(r);
        h = (h * 31 + (r === r ? r * 1e6 : 7)) % 1000000007;
    }
    return [h, out];
}
{
    const xs = [], adds = [];
    for (let i = 0; i < 64; i++) { xs.push(f32(i * 1.37 + 0.1)); adds.push(f32((i % 7) * 0.0317 + 1e-3)); }
    const warm = roundAll(xs, adds)[0];
    // Exact sums, NaN, -0, both signs of the residual, and binary32 overflow.
    const px = [3, NaN, -0, 1e-30, 1.5, f32(1.1), 2 ** 64, 1.8446744e19, -0, 1, 0.5, 2 ** 63];
    const pa = [0.25, 1, -0, 1, NaN, f32(3.3), 2 ** 127, 3.4e38, 0, -1, f32(1e-9), 2 ** 127 + 2 ** 126];
    const [, out] = roundAll(xs.concat(px), adds.concat(pa));
    console.log('roundAdd ' + warm + ' ' + out.slice(64).map(show).join(','));
}

// Early returns of ints: an overflow inside a tail exits at its branch; NaN fails `<`.
function clampStep(a, b) {
    if (a < b) return a * 3;
    if (a === b) return 0;
    return a - b;
}
{
    const out = [];
    for (let i = 0; i < 48; i++) out.push(clampStep(i % 7, 3));
    const probes = [[2 ** 45, 2 ** 46 - 1], [5, 5], [-0, 0], [NaN, 1], [1, NaN], [2 ** 46 - 1, -(2 ** 46)], [-4, -2], [7.5, 2]];
    for (const [a, b] of probes) out.push(clampStep(a, b));
    console.log('clampStep ' + out.slice(48).map(show).join(','));
}

// Truth tests, Math.sqrt and a bool return in a tail.
function shape(x, y, flag) {
    if (flag) return Math.sqrt(x * x + y * y);
    const d = x - y;
    if (d) return d > 0 ? d : -d;
    return Infinity;
}
function positive(x) {
    if (x > 0) return true;
    return x === 0;
}
{
    const out = [], bools = [];
    for (let i = 0; i < 48; i++) {
        out.push(shape(i * 0.5, 3, i & 1));
        bools.push(positive(i - 24));
    }
    const probes = [[3, 4, 1], [3, 4, 0], [4, 3, 0], [2, 2, 0], [NaN, 1, 0], [-0, 0, 0], [1, 1, 0.5], [9, 0, NaN]];
    for (const [x, y, f] of probes) out.push(shape(x, y, f));
    for (const x of [-0, NaN, -1, 2]) bools.push(positive(x));
    console.log('shape ' + out.slice(48).map(show).join(',') + ' ' + bools.slice(48).join(','));
}

// Rebinding the fround alias makes its identity guard fail: the tail exits at its branch.
let alias = Math.fround;
function aliased(x) {
    const r = alias(x);
    if (r === x) return 1;
    return alias(x * 2) === x * 2 ? 2 : 3;
}
{
    let t = 0;
    for (let i = 0; i < 48; i++) t += aliased(i * 0.1);
    alias = (x) => Math.round(x);
    let u = 0;
    for (let i = 0; i < 48; i++) u += aliased(i * 0.1);
    console.log('aliased ' + t + ' ' + u);
}
