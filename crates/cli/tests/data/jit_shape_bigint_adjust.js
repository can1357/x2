// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: true true true true true
// STDOUT: true 0 true 1
// STDOUT: true true

function residue(x, b) {
    const r = x % b;
    return r >= 0 ? r : b + r;
}
function adjust(r, b) {
    return 0n > r ? r + b : r;
}
function matches(r, b, expected) {
    const v = r < 0n ? b + r : r;
    return v === expected;
}
const m = (1n << 253n) + 9n;
const u = 1n << 190n;
const huge = 1n << 1700n;
let correct = true;
for (let i = 0; i < 1200; i++) {
    const x = (i & 1) ? u : -u;
    const expected = (i & 1) ? u : m - u;
    if (residue(x, m) !== expected || adjust(x, m) !== expected || !matches(x, m, expected)) correct = false;
}
// A negative modulus does not make this Euclidean remainder; use the actual ADD.
console.log(correct, residue(-u, -m) === -m - u, residue(0n, m) === 0n,
            adjust(-huge, huge + 3n) === 3n, adjust(huge, 7n) === huge);
// After warming both arms with BigInts, a non-BigInt addend may require coercion,
// but only on the addition path. A mixed Number still raises exactly there.
let calls = 0;
const operand = { valueOf() { calls++; return 11n; } };
console.log(adjust(u, operand) === u, calls, adjust(-u, operand) === 11n - u, calls);
let threw = false;
try { adjust(-u, 1); } catch (e) { threw = e instanceof TypeError; }
console.log(threw, adjust(0n, 1) === 0n);
