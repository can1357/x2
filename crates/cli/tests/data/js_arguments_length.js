// RUN: %tiers %s
// STDOUT-FILE: js_arguments_length.out
// `arguments.length` and rest parameters through every call path, hot enough for each tier
// to compile the callers: plain, method, `new` and class constructor calls with missing and
// excess arguments, `call`/`apply`/`Reflect.apply`/`bind`, callbacks, default parameters
// reading `arguments.length`, arrows reading the enclosing count, rest arrays with a count,
// and functions whose `arguments` escapes (an object then, as before).
"use strict";

function count(a, b) { return arguments.length; }
function none() { return arguments.length; }
function withDefault(a = arguments.length, b = a + arguments.length) { return [a, b]; }
function viaArrow() { return (() => arguments.length)(); }
function escapes() { return Array.prototype.slice.call(arguments).join("+") + "/" + arguments.length; }
function restOnly(...rest) { return rest.length + ":" + rest.join(","); }
function restAndCount(first, ...rest) { return [first, rest.join(","), arguments.length].join("|"); }
function restSpread(...rest) { return Math.max(...rest); }
function restMutated(...rest) { rest.push("x"); return rest; }
function Ctor(a) { this.count = arguments.length; this.a = a; }
class Klass {
  constructor(a, b) { this.count = arguments.length; this.sum = (a ?? 0) + (b ?? 0); }
  method(x) { return arguments.length * 10 + (x ?? 0); }
  static rest(...values) { return values.length + arguments.length; }
}
class Rested {
  constructor(...values) { this.values = values; this.count = arguments.length; }
}
class Derived extends Klass {
  constructor(...args) { super(...args); this.derived = arguments.length; }
}

const lines = [];
let last = "";
for (let i = 0; i < 4000; i++) {
  const k = new Klass(1, 2, 3);
  const row = [
    count(), count(1), count(1, 2), count(1, 2, 3), count(undefined), none(), none(1, 2, 3, 4, 5, 6),
    withDefault().join(), withDefault(undefined).join(), withDefault(7).join(), withDefault(7, 8, 9).join(),
    viaArrow(), viaArrow(1, 2), escapes(), escapes(1, 2),
    restOnly(), restOnly(1), restOnly(1, 2, 3), restAndCount(), restAndCount(1), restAndCount(1, 2, 3),
    restSpread(1, 5, 3), restMutated(1).join(),
    new Ctor().count, new Ctor(1, 2).count, k.count, k.sum, new Klass().count,
    k.method(), k.method(1), k.method(1, 2), Klass.rest(), Klass.rest(1, 2),
    new Rested().count, new Rested(1, 2).values.join(), new Derived(4, 5, 6).derived, new Derived().count,
    count.call(null, 1), count.apply(null, [1, 2, 3]), Reflect.apply(none, null, [1]), count.bind(null, 1)(2, 3),
    [1, 2, 3].map(count).join(), [9].map(restAndCount).join(),
    count.length, none.length, restAndCount.length, Klass.length, Rested.length,
  ].join(" ");
  if (row !== last) lines.push(`${i}: ${row}`);
  last = row;
}
console.log(lines.join("\n"));
