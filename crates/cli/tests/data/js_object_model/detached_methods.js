// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
"use strict";
class Counter {
  constructor() { this.n = 0; }
  add(k, extra) { if (this === undefined) return "detached:" + k + ":" + extra; this.n += k + (extra ?? 0); return this.n; }
  static make(k) { return this === undefined ? "static detached:" + k : new this().add(k); }
  static plain(k) { return "plain:" + k; }
}
class Twice extends Counter {
  add(k) { return typeof this === "object" ? super.add(k * 2) : "twice detached:" + k; }
}
const c = new Counter(), t = new Twice();
const add = c.add, make = Counter.make;
const apply = (fn, ...args) => fn(...args);
const call1 = (fn, x) => fn(x);
let receiver = 0, detached = "";
for (let i = 0; i < 300; i++) {
  receiver += c.add(i) + c.add(i, 1) + t.add(i);
  const shapes = [c, t];
  receiver += shapes[i & 1].add(1);
  if (i % 100 === 0) detached += add(i, i + 1) + " " + call1(add, i) + " " + apply(make, i) + " " + call1(Counter.plain, i) + ";";
  if (i === 299) detached += call1(t.add, i) + ";";
}
// STDOUT: 36190925 90150 90000
console.log(receiver, c.n, t.n);
// STDOUT: detached:0:1 detached:0:undefined static detached:0 plain:0;detached:100:101 detached:100:undefined static detached:100 plain:100;detached:200:201 detached:200:undefined static detached:200 plain:200;twice detached:299;
console.log(detached);
// STDOUT: 90153 detached:3:4 detached:1:0,detached:2:1 static detached:5 5
console.log(add.call(c, 1, 2), Reflect.apply(add, undefined, [3, 4]), [1, 2].map(add).join(), make(5), Counter.make(5));
// STDOUT: 2 1 number
console.log(add.length, make.length, typeof add.bind(c)(1));
class Gen { constructor() { this.k = 10; } *items(n) { for (let i = 0; i < n; i++) yield this === undefined ? "u" + i : this.k + i; } }
const gen = new Gen(), items = gen.items;
// STDOUT: 10,11 u0,u1 detached:a:0b
console.log([...gen.items(2)].join(), [...items(2)].join(), "ab".replace("a", add));
// The native .apply entry must pass the full argument slice to the slow binder,
// even when the rest/arguments input is much longer than the callee's frame.
function many(first, ...rest) { return [this.n, first, rest.length, rest[99], arguments[100]].join(); }
// STDOUT: -1,0,100,100,100
console.log(many.apply({n: -1}, Array.from({length: 101}, (_, i) => i)));
