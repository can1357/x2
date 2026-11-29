// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: classes.out
const sym = Symbol("s");
class A {
  constructor() { this.x = 1; }
  m() { return 1; }
  get g() { return 2; }
  set g(v) {}
  get onlyGet() { return 3; }
  [sym]() { return 4; }
  get [Symbol.toStringTag]() { return "AA"; }
  static s() {}
  static sf = 5;
  static get sg() { return 6; }
}
class B extends A { n() {} static t() {} }
const show = (o) => {
  console.log(JSON.stringify(Reflect.ownKeys(o).map(String)));
  for (const k of Reflect.ownKeys(o)) {
    const d = Object.getOwnPropertyDescriptor(o, k);
    console.log(String(k), Object.keys(d).join(","), d.writable, d.enumerable, d.configurable, typeof d.value, typeof d.get, typeof d.set);
  }
};
show(A.prototype); show(A); show(B.prototype); show(B);
console.log(JSON.stringify([Object.keys(A.prototype), Object.getOwnPropertyNames(A), Object.getOwnPropertySymbols(A.prototype).map(String)]));
const a = new A();
console.log(String(a), Object.prototype.toString.call(a));
Object.defineProperty(A.prototype, "m", { enumerable: true });
console.log(JSON.stringify(Object.keys(A.prototype)));
for (const k in a) console.log("forin", k);
Object.defineProperty(A.prototype, "m", { writable: false });
try { a.m = 5; } catch (e) { console.log(e.constructor.name); } console.log(a.m === A.prototype.m, Object.hasOwn(a, "m"));
Object.defineProperty(A.prototype, "m", { get() { return "getter"; } });
console.log(a.m, JSON.stringify(Object.getOwnPropertyDescriptor(A.prototype, "m")));
Object.defineProperty(A.prototype, sym, { value: 9, enumerable: false });
console.log(a[sym]);
Object.defineProperty(A.prototype, Symbol.toStringTag, { value: "Zed" });
console.log(String(a));
delete A.prototype.m; console.log(a.m, "m" in a);
Object.defineProperty(A, "s2", { value: 1, enumerable: true });
console.log(JSON.stringify([Object.keys(A), Object.getOwnPropertyNames(A)]));
Object.freeze(A.prototype);
console.log(Object.isFrozen(A.prototype), Object.isExtensible(A.prototype));
try { "use strict"; A.prototype.zz = 1; } catch (e) { console.log(e.constructor.name); }
console.log(A.prototype.zz);
Object.freeze(A);
console.log(Object.isFrozen(A));
try { A.q = 1; } catch (e) { console.log(e.constructor.name); }
console.log(A.q);

{
class A3 { m(){} static s(){ return this === A; } static get sg(){ return this === A ? "sg-ok" : "bad"; } static set sg(v){ A3.sv = v; } static sf = 5; }
class B3 extends A3 {}
console.log(A3.name, A3.length, typeof A3.call, A3.s(), A3.sg, B3.sg, B3.s());
A3.sg = 3; console.log(A3.sv);
console.log(JSON.stringify([Object.getOwnPropertyNames(A), Object.getOwnPropertyNames(A3.prototype)]));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(A3, "sf"), (k, v) => typeof v === "function" ? "fn:" + v.name : v));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(A3, "s"), (k, v) => typeof v === "function" ? "fn:" + v.name : v));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(A3, "name"), (k, v) => typeof v === "function" ? "fn:" + v.name : v));
const sym = Symbol("k");
class C { [sym]() { return 1; } static [sym]() { return 2; } get [Symbol.toStringTag]() { return "CC"; } }
console.log(new C()[sym](), C[sym](), Object.prototype.toString.call(new C()));
for (const k in new C()) console.log("k", k);
class D { a = 1; m() {} }
const d = new D(); d.m2 = 1;
for (const k in d) console.log("dk", k);
console.log(Object.keys(D.prototype));

}
