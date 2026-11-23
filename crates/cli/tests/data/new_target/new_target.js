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
