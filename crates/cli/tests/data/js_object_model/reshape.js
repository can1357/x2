// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: P:undefined true undefined 0
// STDOUT: P:2 true true undefined
// STDOUT: P:0 true
// STDOUT: b true false true
// STDOUT: buf2 true true 2
// STDOUT: [] false TypeError TypeError TypeError: boom
// STDOUT: []
// STDOUT: ["extra"] Error MyErr Error: x true
// STDOUT: function close bound close
// [[SetPrototypeOf]] on non-dict objects
class Base { hello() { return "hello " + this.length; } }
const u8 = new Uint8Array(3);
const P = { tag() { return "P:" + this.length; } };
Object.setPrototypeOf(u8, P);
console.log(u8.tag(), Object.getPrototypeOf(u8) === P, u8.length, u8[0]);
const arr = [1, 2];
Object.setPrototypeOf(arr, P);
console.log(arr.tag(), Object.getPrototypeOf(arr) === P, Array.isArray(arr), typeof arr.push);
function f() {}
Object.setPrototypeOf(f, P);
console.log(f.tag(), Object.getPrototypeOf(f) === P);
class A { a() { return "a"; } }
class B { b() { return "b"; } }
const x = new A();
Object.setPrototypeOf(x, B.prototype);
console.log(x.b(), x instanceof B, x instanceof A, Object.getPrototypeOf(x) === B.prototype);
class Buf extends Uint8Array { hi() { return "buf" + this.length; } }
const raw = new Uint8Array(2);
Object.setPrototypeOf(raw, Buf.prototype);
console.log(raw.hi(), raw instanceof Buf, raw instanceof Uint8Array, raw.length);
const e = new TypeError("boom", { cause: 1 });
console.log(JSON.stringify(Object.keys(e)), Object.getOwnPropertyNames(e).includes("__js_stack__"), e.constructor.name, e.name, String(e));
const ks = []; for (const k in e) ks.push(k); console.log(JSON.stringify(ks));
class MyErr extends Error { constructor(m) { super(m); this.extra = 1; } }
const m = new MyErr("x"); console.log(JSON.stringify(Object.keys(m)), m.name, m.constructor.name, String(m), m instanceof Error);
class C2 { close() {} }
const g = new C2().close; console.log(typeof g, g.name, g.bind(null).name);
