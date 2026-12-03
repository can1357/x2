// RUN: %tiers %s
// STDOUT-FILE: jit_js_rest_method_inline.out
// Methods with a rest parameter or `arguments`, found on their class (known by identity),
// called from a function a trace inlines: bound as the interpreter binds them.
class Store {
  #bias = 1;
  run(store, fn, ...args) { return fn(store + this.#bias, ...args) + args.length; }
  count() { return arguments.length; }
  first(a, ...rest) { return rest.length === 0 ? a : rest[rest.length - 1]; }
  static pack(...all) { return all; }
}
const s = new Store();
function add(a, b = 0, c = 0) { return a + (b ?? 0) + (c ?? 0); }
function inner(i) {
  return s.run(i, add) + s.run(i, add, 1) + s.run(i, add, 1, 2) + s.count(i, i) + s.count()
    + s.first(i) + s.first(i, 7) + Store.pack(i, 1).length + Store.pack().length;
}
function outer(n) {
  let t = 0;
  for (let i = 0; i < n; i++) {
    const v = inner(i);
    t += Number.isNaN(v) ? 1 : v;
  }
  return t;
}
console.log(outer(4000));
// The rest array is a fresh array each call and escapes.
const kept = [];
function keep(i) { const all = Store.pack(i, i + 1); if (i % 1000 === 0) kept.push(all); return all[1]; }
let sum = 0;
for (let i = 0; i < 4000; i++) sum += keep(i);
console.log(sum, JSON.stringify(kept));
// Replacing the method is seen at the next call.
Store.prototype.first = function (a, ...rest) { return -rest.length; };
console.log(outer(50));
