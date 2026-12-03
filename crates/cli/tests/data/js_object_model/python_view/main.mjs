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
// STDOUT-FILE: main.out
// Python code handed a JavaScript object sees a mapping whose accessor keys hold
// `undefined`, never the getter, whether the accessor was written in a literal or defined,
// and whether the object still shares its layout or has a table of its own. A Python store
// over such a key leaves the accessor in place for JavaScript; a Python copy holds no getter.
import h from "./helper.py";
const lines = [];
const note = (label, make) => {
  let shown;
  try { shown = JSON.stringify(make()); } catch (error) { shown = `${error.constructor.name}: ${String(error.message).slice(0, 60)}`; }
  lines.push(`${label}: ${shown}`);
};
function getter() { return this.b + 40; }
function setter(value) { this.b = value; }
const makers = {
  literal: i => ({ a: i, b: 2, get x() { return this.b + 40; } }),
  literalPair: i => ({ a: i, b: 2, get x() { return this.b + 40; }, set x(value) { this.b = value; } }),
  defined: i => { const o = { a: i, b: 2 }; Object.defineProperty(o, "x", { get: getter, enumerable: true, configurable: true }); return o; },
  definedPair: i => { const o = { a: i, b: 2 }; Object.defineProperty(o, "x", { get: getter, set: setter, enumerable: true, configurable: true }); return o; },
  wide: i => { const o = { a: i, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8, i: 9 }; Object.defineProperty(o, "x", { get: getter, enumerable: true, configurable: true }); return o; },
  ownTable: i => { const o = { a: i, b: 2, get x() { return this.b + 40; } }; o.later = 1; return o; },
};
const descriptor = object => {
  const d = Object.getOwnPropertyDescriptor(object, "x");
  return d === undefined ? "none" : "get" in d ? `accessor ${typeof d.get}/${typeof d.set}` : `data ${JSON.stringify(d.value)}`;
};
for (const [name, make] of Object.entries(makers)) {
  // Warm the read site on untouched objects first.
  let warm = 0;
  for (let i = 0; i < 300; i++) warm += make(i).x;
  note(`${name} warm`, () => warm);
  note(`${name} view`, () => [h.items(make(1)), h.values(make(1)), h.raw(make(1), "x"), h.get(make(1), "x")]);
  note(`${name} copies`, () => [h.copy(make(1)), h.merged(make(1)), h.built(make(1))].map(copy => [typeof copy.x, descriptor(copy), Object.keys(copy).length]));
  note(`${name} equal`, () => [h.same(make(1), make(1)), h.same(make(1), h.copy(make(1)))]);
  note(`${name} store`, () => { const o = make(1); h.setv(o, "x", 5); return [o.x, descriptor(o), h.raw(o, "x"), o.a, make(2).x]; });
  note(`${name} update`, () => { const o = make(1); h.update(o, "x", "s"); return [o.x, descriptor(o), h.raw(o, "x")]; });
  note(`${name} setdefault`, () => { const o = make(1); return [h.setdefault(o, "x", 9), o.x, descriptor(o)]; });
  note(`${name} store data`, () => { const o = make(1); h.setv(o, "b", 10); return [o.x, descriptor(o), o.b]; });
  note(`${name} pop`, () => { const o = make(1); return [h.pop(o, "x"), o.x === undefined, Object.keys(o).join()]; });
  note(`${name} popitem`, () => { const o = make(1); return [h.popitem(o), Object.keys(o).join()]; });
  note(`${name} delete`, () => { const o = make(1); h.delete(o, "x"); return [o.x === undefined, descriptor(o), make(3).x]; });
  note(`${name} hot after store`, () => {
    const objects = [];
    for (let i = 0; i < 8; i++) objects.push(make(i));
    h.setv(objects[3], "x", 100);
    h.setv(objects[5], "b", 1);
    let sum = 0;
    for (let round = 0; round < 200; round++) for (const object of objects) sum += object.x;
    return [sum, h.raw(objects[3], "x"), h.raw(objects[4], "x")];
  });
}
console.log(lines.join("\n"));
