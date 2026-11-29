// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: true,1,2 true,1,2 true,1,3 1,4 true,undefined,undefined,undefined,true true,true,true,undefined
// STDOUT: once 1
// STDOUT: true 50 true false
// STDOUT: 3,undefined,1,1-2 ,undefined,0, 2 2 none
const { EventEmitter } = require("events");
class A { get g() { return this === b; } static s() { return this === B; } }
A.prototype.f = function (x, y) { return [this === b, x, y].join(); };
A.prototype.arrow = (x, y) => [x, y].join();
A.sf = function () { return this === B; };
class B extends A {
  f1(x) { return super.f(x, 2); }
  f2(...a) { return super.f(...a); }
  f3(k, x) { return super[k](x, 3); }
  arrow1(x) { return super.arrow(x, 4); }
  vals() { return [super.g, typeof super.s, typeof super.sf, typeof super.nothing, super.constructor === A].join(); }
  static s() { return [super.s(), super.sf(), super["sf"](), typeof super.f].join(); }
}
const b = new B();
let out;
for (let i = 0; i < 50; i++) out = [b.f1(1), b.f2(1, 2), b.f3("f", 1), b.arrow1(1), b.vals(), B.s()];
console.log(out.join(" "));
class E extends EventEmitter {
  on(type, l) { return super.on(type, l); }
  once(...a) { return super.once(...a); }
  fire(k, ...a) { return super[k](...a); }
}
const e = new E();
e.setMaxListeners(100);
let n = 0;
for (let i = 0; i < 50; i++) e.on("x", () => n++) === e || console.log("bad");
e.once("y", (v) => console.log("once", v));
console.log(e.fire("emit", "x"), n, e.fire("emit", "y", 1), e.fire("emit", "y", 2));
class L extends Array {
  p() { return [super.pop(), typeof super.copy, super.slice(0, 1).length, super["join"]("-")].join(); }
  static of2() { return super.of(1, 2).length; }
}
class M extends Map { get(k) { return super.get(k) ?? "none"; } }
for (let i = 0; i < 50; i++) out = [L.from([1, 2, 3]).p(), new L().p(), L.of2(), new M([[1, 2]]).get(1), new M().get(1)];
console.log(out.join(" "));
