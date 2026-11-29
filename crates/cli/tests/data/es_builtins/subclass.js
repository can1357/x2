// RUN: %tiers %s
// STDOUT-FILE: subclass.bun.out
class DisposableString extends String {
  [Symbol.dispose]() { console.log("dispose", this + ""); }
  async [Symbol.asyncDispose]() { console.log("asyncDispose", `${this}`); }
}
const d = new DisposableString("/tmp/x");
console.log(typeof d, d instanceof DisposableString, d instanceof String, d + "", String(d), d.length, d[1], d.toUpperCase(), d.valueOf());
{ using u = new DisposableString("/tmp/u"); }
const s = new String("ab"); console.log(typeof s, s.length, s + "c", s == "ab", s === "ab", JSON.stringify(Object(s).valueOf()));
console.log(typeof String("q"), String(Symbol("z")));
class N extends Number { twice() { return this * 2; } }
const n = new N(21); console.log(n.twice(), n.toFixed(1), n + 1, typeof new Number(3), new Number(3) + 1);
class Bo extends Boolean {}; console.log(new Bo(false).valueOf(), true.toString(), false.valueOf(), (new Boolean(false)).toString());
class O extends Object { constructor() { super(); this.a = 1; } }; const o = new O(); console.log(o.a, o instanceof O, o instanceof Object);
try { String.prototype.toString.call({}) } catch (e) { console.log(e instanceof TypeError) }
class Stack extends Array {
  peek() { return this[this.length - 1]; }
  get top() { return this.peek(); }
}
const st = new Stack();
st.push(1, 2, 3);
console.log(st.length, st.peek(), st.top, st instanceof Stack, st instanceof Array, Array.isArray(st), JSON.stringify(st));
const m = st.map((x) => x * 2);
console.log(m instanceof Stack, m.constructor === Stack, JSON.stringify(m), m.peek());
const f = st.filter((x) => x > 1); console.log(f instanceof Stack, f.length);
console.log(Stack.from([4, 5]) instanceof Stack || "from-plain", new Stack(3).length, [...st].join(), st.join("-"));
st.foo = 7; console.log(st.foo, Object.keys(st).join());
class B extends Array { constructor(...a) { super(...a); this.tag = "b"; } }
const b = new B(1, 2); console.log(b.length, b.tag, b[1], String(b));
console.log(Object.getPrototypeOf(Array) === Function.prototype, Array.prototype.slice.call(st, 1) instanceof Stack);
for (const x of new Stack(7, 8)) console.log("it", x);
function F(a) { this.a = a; }
F.prototype.hello = function () { return "h" + this.a; };
class X extends F {
  constructor(a) { super(a); this.b = 2; }
  both() { return this.hello() + this.b; }
}
const x = new X(1);
console.log(x.a, x.b, x.hello(), x.both(), x instanceof X, "hello" in x, typeof X);
class Y extends F {}
const y = new Y(5); console.log(y.a, y.hello());
function G() { return { replaced: true }; }
class Z extends G { constructor() { super(); } }
console.log(JSON.stringify(new Z()));
function Emitter() { this.events = {}; }
Emitter.prototype.on = function (n, f) { (this.events[n] ||= []).push(f); return this; };
Emitter.prototype.emit = function (n, v) { for (const f of this.events[n] || []) f(v); };
class Bus extends Emitter { send(v) { this.emit("m", v); } }
const bus = new Bus(); bus.on("m", (v) => console.log("got", v)); bus.send(42);
let total = 0;
for (let i = 0; i < 300; i++) { const h = new Stack(); h.push(i); total += h.peek() + new X(i).a + new String("ab").length; }
console.log("hot", total);
class Fn extends Function { twice(x) { return this(x) * 2; } }
const fx = new Fn("a", "return a + 1");
console.log(fx(20), fx instanceof Fn, fx instanceof Function, fx.twice(1));
