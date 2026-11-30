// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// STDOUT: hot 2010990
// STDOUT: hot 2010990
// STDOUT: hot 2010990
// STDOUT: plain 3 5 3,3 2 11
// STDOUT: aliases 1,1 7
// STDOUT: params 1,2 1,5 7,7 11 8 5
// STDOUT: tdz 1 ReferenceError ReferenceError,2 1 ReferenceError true
// STDOUT: loops 0,2,4 10,11,12
// STDOUT: const TypeError,1 4 10,10 6

// Captured bindings a closure holds by value: parameters nothing writes and `const`s every
// capturing closure is made after. A closure made before a const's initialization, a
// hoisted declaration, a `switch` case, a written parameter or one aliased by `arguments`
// or `eval` keeps a cell.
"use strict";
const out = [];
const log = (...a) => out.push(a.join(" "));
function plain(a, b) { return () => a + b; }
function written(a) { const f = () => a; a = 5; return f(); }
function writtenInside(a) { const f = () => (a += 1); f(); return [f(), a]; }
function deepWrite(a) { return () => () => { a++; return a; }; }
function viaArguments(a) { const f = () => a; arguments[0] = 9; return [f(), arguments.length]; }
function viaEval(a) { const f = () => a; eval("a = 7"); return f(); }
function defaults(a, b = a + 1) { return () => [a, b]; }
function closureInParams(a, f = () => a) { return [f(), (() => a)()]; }
function patterns({ x }, [y] = [10], ...rest) { return () => x + y + rest.length; }
function forOf(a) { const f = () => a; for (a of [4, 5]) {} return f(); }
function before() { const f = () => x; const x = 1; return f(); }
function beforeTdz() { const f = () => x; try { f(); } catch (e) { return e.name; } const x = 1; return "no"; }
function hoisted() { const r = g(); const x = 2; function g() { try { return x; } catch (e) { return e.name; } } return [r, g()]; }
function loop() { const fs = []; for (let i = 0; i < 3; i++) { const v = i * 2; fs.push(() => v); } return fs.map(f => f()); }
function loopBefore() { const fs = []; for (let i = 0; i < 3; i++) { fs.push(() => w); const w = i + 10; } return fs.map(f => f()); }
function cases(n) { switch (n) { case 0: const x = 1; case 1: return () => { try { return x; } catch (e) { return e.name; } }; } }
function selfInit() { const z = [() => z]; return z[0]() === z; }
function constAssign() { const q = 1; const f = () => { try { q = 2; } catch (e) { return e.name; } }; return [f(), q]; }
function constEval() { const c = 4; return (() => eval("c"))(); }
function* gen(a) { const c = 9; yield (() => a + c)(); yield (() => c + 1)(); }
class Box { constructor(v) { const k = 3; this.get = () => v * k; } }
for (let round = 0; round < 3; round++) {
    let hot = 0;
    for (let i = 0; i < 2000; i++) { const m = i % 7; hot += plain(m, i)() + (() => m)(); }
    log("hot", hot);
}
log("plain", plain(1, 2)(), written(1), writtenInside(1), deepWrite(1)()(), deepWrite(10)()());
log("aliases", viaArguments(1), viaEval(1));
log("params", defaults(1)(), defaults(1, 5)(), closureInParams(7), patterns({ x: 1 })(), patterns({ x: 1 }, [5], 6, 7)(), forOf(1));
log("tdz", before(), beforeTdz(), hoisted(), cases(0)(), cases(1)(), selfInit());
log("loops", loop(), loopBefore());
log("const", constAssign(), constEval(), [...gen(1)], new Box(2).get());
console.log(out.join("\n"));
