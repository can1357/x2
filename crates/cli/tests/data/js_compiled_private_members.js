// RUN: %tiers %s
// STDOUT: 9039000 6000 3000 30 30 210
// Private members in compiled code: own-field reads, stores, declarations and brand
// checks, with subclass instances, accessors, records and failed checks taking the slow paths.
class P {
  #a = 1;
  #b;
  #m() { return this.#a * 2; }
  static has(o) { return #a in o; }
  constructor(x) { this.#b = x; }
  get() { return this.#a + this.#b + this.#m(); }
  set(v) { this.#a = v; return this.#a; }
  box(k) { this.#b = { k }; return this.#b.k; }
}
class Q extends P {
  #c = 3;
  c() { return this.#c; }
}
class R {
  #x = 0;
  get #v() { return this.#x; }
  set #v(n) { this.#x = n; }
  bump() { this.#v = this.#v + 1; return this.#v; }
}
class Base { constructor(o) { return o; } }
class Stamp extends Base {
  #f = 7;
  static f(o) { return o.#f; }
}
let s = 0, h = 0, t = 0, err = 0, dup = 0, stamped = 0;
const r = new R();
function step(i) {
  const p = new P(i);
  s += p.get() + p.set(i & 7) + p.box(i & 3);
  const q = new Q(i);
  s += q.get() + q.c();
  if (P.has(p)) h++;
  if (P.has(q)) h++;
  if (P.has({})) h += 100;
  t = r.bump();
  if (i % 100 === 0) {
    try { P.prototype.get.call({}); } catch (e) { if (e instanceof TypeError) err++; }
    const o = {};
    new Stamp(o);
    stamped += Stamp.f(o);
    try { new Stamp(o); } catch (e) { if (e instanceof TypeError) dup++; }
  }
}
for (let i = 0; i < 3000; i++) step(i);
console.log(s, h, t, err, dup, stamped);
