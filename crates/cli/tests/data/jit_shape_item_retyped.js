// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// Loops whose array items (`total`) or invariant factor (`scaled`) are ints in their first
// calls and doubles from then on: each is retrained once, then runs its double root.
// `flipping` gets int and double arrays in turn: retrained at most once, then side traces;
// no anchor is given up.

function total(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i] / 3; return s; }
function scaled(a, k) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i] * k; return s; }
function flipping(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i] / 3; return s; }

const ints = Array.from({ length: 2000 }, (_, i) => i);
const doubles = Array.from({ length: 2000 }, (_, i) => i + 0.5);
for (let k = 0; k < 30; k++) total(ints), scaled(ints, 2);
let r;
for (let k = 0; k < 300; k++) r = [total(doubles), scaled(ints, 0.5)];
let f = 0;
for (let k = 0; k < 600; k++) f += flipping(k % 2 ? ints : doubles);

// STDOUT: 666666.6666666666 999500 1333000
console.log(r[0], r[1], f / 300);
