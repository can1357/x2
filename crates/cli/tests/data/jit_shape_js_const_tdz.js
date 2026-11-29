// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: ReferenceError 1 ReferenceError number ReferenceError 8 ReferenceError 4 85000

// Module `const`s that a hoisted function can read before their initializer ran: the read
// is a real binding read with its temporal dead zone, never the folded constant.
function name(e) { return e instanceof ReferenceError ? "ReferenceError" : String(e); }

let early;
try { early = main(); } catch (e) { early = name(e); }
const N = 1;
function main() { return N; }

var x;
try { x = kind(); } catch (e) { x = name(e); }
const M = 5;
function kind() { return typeof M; }

let fromStatic;
class C { static { try { fromStatic = g(); } catch (e) { fromStatic = name(e); } } }
const K = 7;
function g() { return K + 1; }

// The declarator list runs `f` between its initializers.
const A = 1, B = f(), Z = 3;
function f() { try { return A + Z; } catch (e) { return name(e); } }

function sum(n) { let s = 0; for (let i = 0; i < n; i++) s += N + M + K + A + Z; return s; }
console.log(early, main(), x, kind(), fromStatic, g(), B, f(), sum(5000));
