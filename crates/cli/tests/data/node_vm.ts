// RUN: --jit=off --baseline=off %s
// RUN: %s
// STDOUT-FILE: node_vm.out

import vm, { Script, createContext, isContext, runInContext, runInNewContext, runInThisContext } from "node:vm";

for (const bad of ["return 3", "const x = ;", "let x: number = 1", "import x from 'm'"]) {
	try { new Script(bad); console.log("accepted", bad); } catch (e) { console.log(e.name); }
}
const source = "input += 1; var recorded = input * 2; this.saved = recorded; if (input > 0) { saved + 1 }";
const program = vm.createScript(source, "probe.js");
const sandbox = { input: 4 };
const c = createContext(sandbox);
console.log(c === sandbox, createContext(c) === c, isContext(c), isContext({}), c.input);
console.log(program.runInContext(c), c.saved, c.recorded, c.input);
c.input = 10;
console.log(program.runInContext(c), c.saved, c.recorded, c.input);
console.log(runInContext("let hidden = saved; const fixed = 3; function next() { return ++hidden + fixed }; next()", c));
console.log(runInContext("next()", c), c.hidden, typeof c.next);
for (const src of ["let hidden", "fixed = 2", "'use strict'; missingName = 1"]) {
	try { runInContext(src, c); console.log("unexpected success"); } catch (e) { console.log(e.name); }
}
console.log(runInContext("this === globalThis && globalThis.Array === Array", c), runInContext("globalThis", c) === c);
console.log(runInContext("typeof Bun + ',' + typeof process + ',' + typeof setTimeout", c));
c.recorded = 100;
console.log(runInContext("[recorded, this.recorded].join(',')", c));
console.log(runInContext("(0, eval)('this === globalThis && typeof process === \"undefined\"')", c));
const other = { input: 20 };
console.log(program.runInNewContext(other), other.input, isContext(other));
console.log(runInNewContext("typeof hidden", c));
console.log(isContext(createContext(Object.freeze({ fixed: true }))));
const localOnly = 42;
console.log(runInThisContext("typeof localOnly"), runInThisContext("globalThis") === globalThis);
try { program.runInContext({}); } catch (e) { console.log(e.code); }
