// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_const_prefix.js.out

'use strict';
// Primitive `const`s of the module's inert prefix, read from hoisted functions: the reads
// fold to the constant. `counter` and `AFTER` come after a `let` and stay bindings.
const N = 10, F = -2.5, S = "s", T = true, U = undefined, Z = null;
;
const LIMIT = 5000;
let counter = 5;
const AFTER = 4;

function plain() { return [N, F, S, T, U, Z, LIMIT, AFTER, counter].join(","); }
function param(N) { return N; }
function local() { let N = 2; return N; }
function block() { { const N = "inner"; return N; } }
function kinds() { return typeof N + typeof S + typeof U + typeof Z; }
function nested() { return () => N + 1; }
function* gen() { yield N; yield N + 1; }
async function later() { return N; }
class Box { m() { return N; } static s = N; }
function bump() { counter += 1; return counter; }
function loop() {
    let s = 0;
    for (let i = 0; i < LIMIT; i++) {
        if (i < N) s += 2; else s += 1;
        s += AFTER;
    }
    return s;
}
function countdown() { let i = LIMIT, steps = 0; while (i > N) { i -= 1; steps += 1; } return steps; }

console.log(plain(), param(1), local(), block(), kinds(), nested()(), N);
console.log([...gen()].join(), new Box().m(), Box.s, bump(), plain());
console.log(loop(), loop(), countdown(), countdown());
later().then((v) => console.log(v));
