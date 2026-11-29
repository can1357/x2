// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: 46350 299 sub:1 object299
// STDOUT: get:u 299 get:u 299
// STDOUT: set:u 5
// STDOUT: 7
// STDOUT: get:u u function function
// STDOUT: set:u 9
// STDOUT: static set u 1
// STDOUT: static set function 2
// STDOUT: function 0 1 get value set value
"use strict";
const tag = (t) => t === undefined ? "u" : typeof t;
class Box {
  constructor() { this.v = 1; }
  get value() { return this === undefined ? "get:u" : this.v; }
  set value(x) { if (this === undefined) { console.log("set:u", x); return; } this.v = x; }
  static get kind() { return tag(this); }
  static set kind(x) { console.log("static set", tag(this), x); }
  get #secret() { return tag(this) + this.v; }
  peek() { return this.#secret; }
}
class Sub extends Box { get value() { return "sub:" + super.value; } }
const b = new Box(), s = new Sub();
const desc = Object.getOwnPropertyDescriptor(Box.prototype, "value");
const get = desc.get, set = desc.set;
const sdesc = Object.getOwnPropertyDescriptor(Box, "kind");
let total = 0;
for (let i = 0; i < 300; i++) { b.value = i; total += b.value; total += s.value.length; }
console.log(total, b.value, s.value, b.peek());
console.log(get(), get.call(b), Reflect.apply(get, undefined, []), [b].map((o) => get.call(o)).join());
set(5); set.call(b, 7); console.log(b.value);
const call0 = (f) => f(), call1 = (f, x) => f(x);
console.log(call0(get), call0(sdesc.get), sdesc.get.call(Box), Box.kind);
call1(set, 9); call1(sdesc.set, 1); Box.kind = 2;
console.log(typeof get, get.length, set.length, get.name, set.name);
