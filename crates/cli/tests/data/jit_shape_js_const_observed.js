// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_const_observed.js.out

// Prefix `const`s that a function writes or reaches through direct `eval`: every use,
// folded reads elsewhere included, still sees the one binding.
const N = 10;
const S = "s";
const LIMIT = 5000;

function write() { try { N = 4; } catch (e) { return e instanceof TypeError; } }
function viaEval() { return eval("N + LIMIT"); }
function both() { return eval("S") + N; }
function plain() { return N * 2 + S.length; }
function loop() { let s = 0; for (let i = 0; i < LIMIT; i++) s += N; return s; }

console.log(write(), N, viaEval(), both(), plain(), loop(), loop());
