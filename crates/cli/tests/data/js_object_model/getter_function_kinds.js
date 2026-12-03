// RUN: %s
// RUN: --jit=off %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: getter_function_kinds.out
"use strict";
// Getters that a read cannot run as a bare frame of `this`: one that reads `arguments` or
// `new.target`, an async function, a generator function, an async generator. Each is
// called as any function is, cold and at a hot read site, defined and written in a literal.
const lines = [];
const hot = (object, key, show) => {
  let last;
  for (let i = 0; i < 400; i++) last = object[key];
  return show(last);
};
const kinds = {
  arguments: [function () { return arguments.length + this.a; }, value => value],
  newTarget: [function () { return new.target === undefined ? this.a : -1; }, value => value],
  async: [async function () { return this.a; }, value => value instanceof Promise],
  generator: [function* () { yield this.a; }, value => value.next().value],
  asyncGenerator: [async function* () { yield this.a; }, value => typeof value.next],
  plain: [function () { return this.a; }, value => value],
};
function read(object) { return object.x; }
for (const [name, [getter, show]] of Object.entries(kinds)) {
  const defined = { a: 3 };
  Object.defineProperty(defined, "x", { get: getter, enumerable: true, configurable: true });
  const pair = { a: 4 };
  Object.defineProperty(pair, "x", { get: getter, set(value) { this.a = value; }, configurable: true });
  const inherited = Object.create(defined);
  inherited.a = 5;
  let site;
  for (let i = 0; i < 400; i++) site = read(i & 1 ? defined : pair);
  lines.push(`${name}: ${show(defined.x)} ${hot(defined, "x", show)} ${hot(pair, "x", show)} ${hot(inherited, "x", show)} ${show(site)}`);
}
const literal = {
  a: 6,
  get viaArguments() { return arguments.length + this.a; },
  get plain() { return this.a; },
};
lines.push(`literal: ${hot(literal, "viaArguments", value => value)} ${hot(literal, "plain", value => value)}`);
console.log(lines.join("\n"));
