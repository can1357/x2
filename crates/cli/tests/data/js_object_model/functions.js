// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ["length","name","prototype"] ["length","name","prototype"]
// STDOUT: length {"value":2,"writable":false,"enumerable":false,"configurable":true}
// STDOUT: name {"value":"f","writable":false,"enumerable":false,"configurable":true}
// STDOUT: prototype {"value":{},"writable":true,"enumerable":false,"configurable":false}
// STDOUT: ["length","name"]
// STDOUT: ["length","name"]
// STDOUT: ["length","name"]
// STDOUT: ["length","name","prototype"] {"value":{},"writable":true,"enumerable":false,"configurable":false}
// STDOUT: 1 2 3 ["y"] ["length","name","prototype","x","y","z"]
// STDOUT: undefined undefined ["length","name","prototype","x"]
// STDOUT: hi true
// STDOUT: ["length","name","prototype","x"] A
// STDOUT: [object Qt]
// STDOUT: TypeError true
// STDOUT: 3
// STDOUT: TypeError
function f(a, b) {}
console.log(JSON.stringify(Object.getOwnPropertyNames(f)), JSON.stringify(Reflect.ownKeys(f).map(String)));
for (const k of ["length","name","prototype"]) console.log(k, JSON.stringify(Object.getOwnPropertyDescriptor(f, k)));
const arrow = (x) => x; console.log(JSON.stringify(Object.getOwnPropertyNames(arrow)));
const o = { m() {} }; console.log(JSON.stringify(Object.getOwnPropertyNames(o.m)));
async function af() {} console.log(JSON.stringify(Object.getOwnPropertyNames(af)));
function* g() {} console.log(JSON.stringify(Object.getOwnPropertyNames(g)), JSON.stringify(Object.getOwnPropertyDescriptor(g, "prototype")));
Object.defineProperty(f, "x", { value: 1, enumerable: false });
f.y = 2;
Object.defineProperty(f, "z", { get() { return 3; }, configurable: true });
console.log(f.x, f.y, f.z, JSON.stringify(Object.keys(f)), JSON.stringify(Object.getOwnPropertyNames(f)));
delete f.y; delete f.z; console.log(f.y, f.z, JSON.stringify(Object.getOwnPropertyNames(f)));
const P = { hello() { return "hi"; } };
Object.setPrototypeOf(f, P); console.log(f.hello(), Object.getPrototypeOf(f) === P);
class A { static x = 1; } console.log(JSON.stringify(Reflect.ownKeys(A)), A.name);
const Q = {}; Object.defineProperty(Q, Symbol.toStringTag, { get() { return "Qt"; } });
console.log(Object.prototype.toString.call(Object.create(Q)));
console.log((new TypeError()).constructor.name, new RangeError("x").constructor === RangeError);
Error.stackTraceLimit = 3; console.log(Error.stackTraceLimit);
try { f.name = "zz"; } catch (e) { console.log(e.constructor.name); }
