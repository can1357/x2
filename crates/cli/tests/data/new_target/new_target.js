// RUN: --jit=off --baseline=off %s
// RUN: %s
// STDOUT-FILE: new_target.bun.out
function F(){ console.log(typeof new.target, new.target === F); }
new F(); F();
class A { constructor(){ console.log(new.target === B); } }
class B extends A {}
new B();
const made = Reflect.construct(F, [], Array);
console.log(Object.getPrototypeOf(made) === Array.prototype, Array.isArray(made));
function G(){ return (() => new.target)(); }
console.log(new G() === G, G());
function H(){ return eval("new.target"); }
console.log(new H() === H, H());
function K(){ return (() => eval("new.target"))(); }
console.log(new K() === K, K());
class P { constructor(){ this.t = new.target; } }
class Q extends P { constructor(){ super(); console.log(this.t === Q, new.target === Q); } }
new Q();
class R { constructor(){ console.log(new.target === S); } }
function S(){}
console.log(typeof Reflect.construct(R, [], S));
console.log(Reflect.construct(H, [], Array) === Array);
const bound = H.bind(null);
console.log(new bound() === H);
function D2(a = new.target){ return a; }
console.log(new D2() === D2, D2());
function* gen(){ yield new.target; }
console.log(gen().next().value);
const o = { m(){ return new.target; } };
console.log(o.m());
for (const source of ["new.target", "() => new.target"]) {
  try { (0, eval)(source); console.log("compiled", source); } catch (e) { console.log(e.name); }
}
console.log(new Function("return new.target")(), typeof new (new Function("return new.target"))());
let total = 0;
function Counter(){ if (new.target) total++; }
for (let i = 0; i < 2000; i++) { new Counter(); Counter(); }
console.log(total);
{
// Classes extending plain functions, and field initializers.
  function Base(){ this.x = 1; }
  Base.s = function(){ return "static"; };
  class D extends Base { constructor(){ super(); this.y = 2; } }
  class E extends Base {}
  const d = new D();
  console.log(d.x, d.y, d instanceof Base, d instanceof D);
  const e = new E();
  console.log(e.x, e instanceof Base, e instanceof E);
  Base.prototype.later = function(){ return "later" + this.x; };
  console.log(d.later(), e.later());
  console.log(Object.getPrototypeOf(D) === Base, D.s(), E.s());
  console.log(Object.getPrototypeOf(D.prototype) === Base.prototype);
  function Ret(){ return { replaced: true }; }
  class F extends Ret { constructor(){ super(); } }
  class G extends Ret {}
  console.log(JSON.stringify(new F()), new F() instanceof F, JSON.stringify(new G()));
  function NT(){ this.nt = new.target; this.arrow = (() => new.target)(); this.ev = eval("new.target"); }
  class H extends NT {}
  class I extends NT { constructor(){ super(); } }
  const h = new H(), i = new I();
  console.log(h.nt === H, h.arrow === H, h.ev === H, i.nt === I, i.arrow === I, i.ev === I);
  class Fld { a = new.target; b = (() => new.target)(); c = eval("new.target"); constructor(){ this.d = new.target; } }
  const f = new Fld();
  console.log(f.a, f.b, f.c, f.d === Fld);
}
