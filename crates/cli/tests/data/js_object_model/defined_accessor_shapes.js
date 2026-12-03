// RUN: %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: defined_accessor_shapes.out
"use strict";
// Objects given accessors by Object.defineProperty, Object.defineProperties and
// Reflect.defineProperty at one site share one layout. Each later change of one object
// (redefinition, conversion, deletion, freezing, new keys) must leave its siblings, and the
// objects the site makes afterwards, as they were, in every tier.
const lines = [];
const attempt = (...actions) => actions.map(action => { try { action(); return "ok"; } catch (error) { return error.constructor.name; } }).join("/");
const note = (label, value) => lines.push(`${label}: ${value}`);
const describe = object => Reflect.ownKeys(object).map(key => {
  const d = Object.getOwnPropertyDescriptor(object, key);
  const flags = (d.enumerable ? "e" : "-") + (d.configurable ? "c" : "-") + ("writable" in d ? (d.writable ? "w" : "-") : "a");
  const body = "value" in d
    ? (typeof d.value === "function" ? `fn ${d.value.name}` : JSON.stringify(d.value))
    : `${d.get ? d.get.name : d.get}/${d.set ? d.set.name : d.set}`;
  return `${String(key)}[${flags}]=${body}`;
}).join(" ");
const orders = object => {
  const seen = [];
  for (const key in object) seen.push(key);
  return [Object.keys(object).join(), seen.join(), JSON.stringify(object), Object.keys({ ...object }).join(),
    Object.entries(object).map(([key, value]) => `${key}=${value}`).join()].join(" | ");
};

function total() { return this.base + this.extra; }
function twice() { return this.base * 2; }
function setBase(value) { this.base = value; }
function setExtra(value) { this.extra = value; }

// One site per kind: a small literal (the first object's values move to a buffer, the
// later ones have a spare word), a literal too wide to reserve spare words (a buffer each),
// a conversion of a data key, a setter only, a pair, the default (hidden, locked)
// attributes, several at once.
function getterOnly(i) {
  const object = { base: i, extra: i & 7 };
  Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
  return object;
}
function roomy(i) {
  const object = {};
  object.base = i;
  object.extra = i & 7;
  Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
  return object;
}
function wide(i) {
  const object = { k0: 0, k1: 1, k2: 2, k3: 3, base: i, k4: 4, k5: 5, k6: 6, extra: i & 7, k7: 7 };
  Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
  Object.defineProperty(object, "double", { get: twice, set: setExtra, enumerable: true, configurable: true });
  return object;
}
function converted(i) {
  const object = { base: i, total: "data", extra: i & 7 };
  Object.defineProperty(object, "total", { get: total });
  return object;
}
function setterOnly(i) {
  const object = { base: i, extra: i & 7 };
  Object.defineProperty(object, "total", { set: setBase, enumerable: true, configurable: true });
  return object;
}
function pair(i) {
  const object = { base: i, extra: i & 7 };
  Reflect.defineProperty(object, "total", { get: total, set: setBase, enumerable: true, configurable: true });
  return object;
}
function locked(i) {
  const object = { base: i, extra: i & 7 };
  Object.defineProperty(object, "total", { get: total });
  return object;
}
function several(i) {
  const object = { base: i, extra: i & 7 };
  Object.defineProperties(object, {
    total: { get: total, enumerable: true, configurable: true },
    twice: { get: twice, set: setExtra, configurable: true },
    plain: { value: i, writable: true, enumerable: true, configurable: true },
    last: { set: setBase, enumerable: true },
  });
  return object;
}
const sites = { getterOnly, roomy, wide, converted, setterOnly, pair, locked, several };

for (const [name, make] of Object.entries(sites)) {
  const objects = [];
  for (let i = 0; i < 24; i++) objects.push(make(i));
  let sum = 0;
  for (let round = 0; round < 40; round++) {
    for (const object of objects) sum += (object.total ?? 1000) + object.extra;
  }
  note(`${name} layout`, describe(objects[5]));
  note(`${name} orders`, orders(objects[5]));
  note(`${name} reads`, sum);
  note(`${name} writes`, attempt(() => { objects[3].total = 50; }, () => { objects[3].base += 1; }) + ` ${objects[3].base} ${objects[3].extra}`);
  note(`${name} sibling`, describe(objects[4]));
}

// Redefinition: the same function, another function, other attributes, the other half.
{
  const objects = [];
  for (let i = 0; i < 12; i++) objects.push(getterOnly(i));
  const read = () => objects.map(object => { try { return object.total; } catch (error) { return error.constructor.name; } }).join();
  let warm = 0;
  for (let round = 0; round < 30; round++) for (const object of objects) warm += object.total;
  note("redefine warm", warm);
  Object.defineProperty(objects[0], "total", { get: total, enumerable: true, configurable: true });
  Object.defineProperty(objects[1], "total", { get: twice });
  Object.defineProperty(objects[2], "total", { get: twice, enumerable: false });
  Object.defineProperty(objects[3], "total", { set: setBase });
  Object.defineProperty(objects[4], "total", { get: undefined });
  Object.defineProperty(objects[5], "total", { configurable: false });
  Object.defineProperty(objects[6], "total", { get() { return "own closure " + this.base; } });
  note("redefine reads", read());
  for (let i = 0; i < 8; i++) note(`redefine ${i}`, describe(objects[i]));
  note("redefine locked", attempt(
    () => Object.defineProperty(objects[5], "total", { get: total }),
    () => Object.defineProperty(objects[5], "total", { get: twice }),
    () => Object.defineProperty(objects[5], "total", { enumerable: false }),
    () => Object.defineProperty(objects[5], "total", { value: 1 }),
    () => { delete objects[5].total; },
  ));
  objects[3].total = 77;
  note("redefine set", `${objects[3].base} ${read()}`);
  let again = 0;
  for (let round = 0; round < 30; round++) for (const object of objects) again += typeof object.total === "number" ? object.total : 1;
  note("redefine again", again);
  note("redefine fresh", describe(getterOnly(3)));
}

// Accessor to data and back, on objects of both storage forms.
for (const make of [getterOnly, roomy, wide, pair]) {
  const objects = [];
  for (let i = 0; i < 10; i++) objects.push(make(i));
  let sum = 0;
  for (let round = 0; round < 20; round++) for (const object of objects) sum += object.total;
  Object.defineProperty(objects[0], "total", { value: 500 });
  Object.defineProperty(objects[1], "total", { value: 501, writable: true });
  Object.defineProperty(objects[2], "total", { value: 502, writable: true, enumerable: false });
  Object.defineProperty(objects[3], "base", { get() { return 40; }, enumerable: true, configurable: true });
  Object.defineProperty(objects[4], "extra", { get: twice, set: setBase });
  Object.defineProperty(objects[5], "total", { value: 1, writable: true });
  Object.defineProperty(objects[5], "total", { get: twice, enumerable: true });
  for (let round = 0; round < 20; round++) for (const object of objects) sum += object.total;
  note(`${make.name} convert sum`, sum);
  note(`${make.name} convert writes`, attempt(() => { objects[0].total = 1; }, () => { objects[1].total = 2; }, () => { objects[4].extra = 9; }));
  for (let i = 0; i < 7; i++) note(`${make.name} convert ${i}`, `${describe(objects[i])} # ${orders(objects[i])}`);
}

// Delete, then define or assign again: the key moves to the end.
{
  const objects = [];
  for (let i = 0; i < 10; i++) objects.push(several(i));
  let sum = 0;
  for (let round = 0; round < 20; round++) for (const object of objects) sum += object.total + object.twice;
  note("delete", attempt(() => { delete objects[0].total; }, () => { delete objects[1].twice; }, () => { delete objects[2].last; }, () => { delete objects[3].base; }));
  Object.defineProperty(objects[0], "total", { get: twice, enumerable: true, configurable: true });
  objects[1].twice = "assigned";
  objects[3].base = 9;
  Object.defineProperty(objects[4], "newer", { get: total, enumerable: true, configurable: true });
  delete objects[4].newer;
  Object.defineProperty(objects[4], "newer", { get: twice, enumerable: true, configurable: true });
  for (let round = 0; round < 20; round++) for (const object of objects) sum += object.total + (typeof object.twice === "number" ? object.twice : 3);
  note("delete sum", sum);
  for (let i = 0; i < 6; i++) note(`delete ${i}`, `${describe(objects[i])} # ${orders(objects[i])}`);
}

// Frozen, sealed and non-extensible objects: before the accessor arrives and after.
{
  const results = [];
  for (const [name, lock] of [["freeze", Object.freeze], ["seal", Object.seal], ["preventExtensions", Object.preventExtensions]]) {
    const before = lock({ base: 1, extra: 2 });
    results.push(`${name} before ` + attempt(
      () => Object.defineProperty(before, "total", { get: total }),
      () => Object.defineProperty(before, "base", { get: total }),
      () => Object.defineProperty(before, "base", { value: 1 }),
    ) + ` ${describe(before)}`);
    const objects = [];
    for (let i = 0; i < 8; i++) objects.push(pair(i));
    let sum = 0;
    for (let round = 0; round < 20; round++) for (const object of objects) sum += object.total;
    lock(objects[2]);
    results.push(`${name} after ` + attempt(
      () => { objects[2].total = 30; },
      () => { objects[2].extra = 4; },
      () => { objects[2].fresh = 1; },
      () => Object.defineProperty(objects[2], "total", { get: twice }),
      () => Object.defineProperty(objects[2], "more", { get: twice }),
      () => { delete objects[2].total; },
    ) + ` ${describe(objects[2])} ${Object.isFrozen(objects[2])} ${Object.isSealed(objects[2])} ${Object.isExtensible(objects[2])}`);
    for (let round = 0; round < 20; round++) for (const object of objects) sum += object.total;
    results.push(`${name} sum ${sum} sibling ${describe(objects[3])} ${Object.isExtensible(objects[3])}`);
  }
  for (const result of results) note("lock", result);
}

// Symbol and index keys, alone and mixed with names.
{
  const tag = Symbol("tag");
  const objects = [];
  for (let i = 0; i < 10; i++) {
    const object = { base: i, extra: 1 };
    Object.defineProperty(object, tag, { get: total, enumerable: true, configurable: true });
    Object.defineProperty(object, "7", { get: twice, enumerable: true, configurable: true });
    Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
    Object.defineProperty(object, 2, { get: total, set: setBase, enumerable: true, configurable: true });
    Object.defineProperty(object, "-1", { get: twice, enumerable: true, configurable: true });
    objects.push(object);
  }
  let sum = 0;
  for (let round = 0; round < 20; round++) for (const object of objects) sum += object[tag] + object[7] + object[2] + object["-1"] + object.total;
  note("keys sum", sum);
  note("keys layout", describe(objects[3]));
  note("keys orders", orders(objects[3]));
  objects[3][2] = 100;
  note("keys set", `${objects[3].base} ${objects[3][tag]} ${objects[3][7]}`);
  const first = { base: 1, extra: 1 };
  Object.defineProperty(first, "10", { get: total, enumerable: true, configurable: true });
  Object.defineProperty(first, "9", { get: twice, enumerable: true, configurable: true });
  note("keys index order", orders(first));
}

// Arrays, functions, class instances, null-prototype objects and prototype objects.
{
  const array = [1, 2, 3];
  Object.defineProperty(array, "total", { get() { return this.length * 10; }, enumerable: true, configurable: true });
  Object.defineProperty(array, 1, { get() { return "one"; }, enumerable: true, configurable: true });
  note("array", `${array.total} ${array[1]} ${array.join()} ${Object.keys(array).join()} ${describe(array)}`);

  function callable() { return 1; }
  Object.defineProperty(callable, "total", { get() { return this.name + "!"; }, configurable: true });
  Object.defineProperty(callable, "both", { get: twice, set: setBase, enumerable: true });
  callable.both = 21;
  note("function", `${callable.total} ${callable.both} ${Object.keys(callable).join()} ${describe(callable)}`);

  class Point {
    constructor(x) {
      this.base = x;
      this.extra = 1;
      Object.defineProperty(this, "total", { get: total, enumerable: true, configurable: true });
    }
    get viaClass() { return this.total + 1; }
  }
  const points = [];
  for (let i = 0; i < 12; i++) points.push(new Point(i));
  let sum = 0;
  for (let round = 0; round < 30; round++) for (const point of points) sum += point.total + point.viaClass;
  Object.defineProperty(points[2], "total", { value: -5 });
  Object.defineProperty(Point.prototype, "viaClass", { get() { return 1; } });
  for (let round = 0; round < 30; round++) for (const point of points) sum += point.total + point.viaClass;
  note("class", `${sum} ${describe(points[1])} # ${describe(points[2])} # ${orders(points[1])}`);

  const bare = [];
  for (let i = 0; i < 10; i++) {
    const object = Object.create(null);
    object.base = i;
    object.extra = 2;
    Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
    bare.push(object);
  }
  sum = 0;
  for (let round = 0; round < 30; round++) for (const object of bare) sum += object.total;
  note("null prototype", `${sum} ${describe(bare[4])} ${orders(bare[4])} ${Object.getPrototypeOf(bare[4])}`);

  // Inherited reads: through a literal prototype, one made by Object.create, and a chain.
  const proto = getterOnly(5);
  Object.defineProperty(proto, "hiddenTotal", { get: twice });
  const children = [];
  for (let i = 0; i < 12; i++) {
    const child = Object.create(i & 1 ? proto : Object.create(proto));
    child.base = i;
    children.push(child);
  }
  sum = 0;
  for (let round = 0; round < 30; round++) for (const child of children) sum += child.total + child.hiddenTotal;
  note("inherited", sum);
  Object.defineProperty(proto, "total", { get: twice, enumerable: true, configurable: true });
  Object.defineProperty(children[3], "total", { get() { return -1; }, enumerable: true, configurable: true });
  Object.defineProperty(children[4], "extra", { value: 100 });
  sum = 0;
  for (let round = 0; round < 30; round++) for (const child of children) sum += child.total + child.hiddenTotal;
  note("inherited redefined", `${sum} ${describe(proto)} # ${describe(children[3])} # ${orders(children[3])}`);
  delete proto.total;
  note("inherited deleted", children.map(child => child.total).join());
  const setProto = { base: 3, extra: 4 };
  Object.setPrototypeOf(setProto, getterOnly(1));
  Object.defineProperty(setProto, "own", { get: total, enumerable: true, configurable: true });
  note("set prototype", `${setProto.total} ${setProto.own} ${describe(setProto)}`);
}

// Getters that change their own object during the read.
{
  const objects = [];
  for (let i = 0; i < 12; i++) {
    const object = { base: i, extra: 1 };
    Object.defineProperty(object, "vanish", {
      get() { delete this.vanish; return "gone " + this.base; }, enumerable: true, configurable: true,
    });
    Object.defineProperty(object, "memo", {
      get() {
        const value = this.base * 3;
        Object.defineProperty(this, "memo", { value, enumerable: true, configurable: true, writable: true });
        return value;
      },
      enumerable: true, configurable: true,
    });
    Object.defineProperty(object, "swap", {
      get() {
        Object.defineProperty(this, "swap", { get: twice, enumerable: true, configurable: true });
        return "first";
      },
      enumerable: true, configurable: true,
    });
    Object.defineProperty(object, "grow", {
      get() { this["added" + this.base] = true; this.count = (this.count ?? 0) + 1; return this.count; },
      enumerable: true, configurable: true,
    });
    objects.push(object);
  }
  const seen = [];
  for (let round = 0; round < 6; round++) {
    for (const object of objects) seen.push(`${object.vanish}/${object.memo}/${object.swap}/${object.grow}`);
  }
  note("self first", seen.slice(0, 3).join(" "));
  note("self later", seen.slice(-3).join(" "));
  note("self layout", `${describe(objects[2])} # ${orders(objects[2])}`);
  note("self fresh", describe((() => { const object = { base: 1, extra: 1 }; Object.defineProperty(object, "vanish", { get: total, enumerable: true, configurable: true }); return object; })()));
}

// One source layout, many keys: the transition table grows, then stops taking layouts.
{
  let sum = 0;
  const kept = [];
  for (let i = 0; i < 1300; i++) {
    const object = { base: i, extra: 1 };
    Object.defineProperty(object, "key" + i, { get: total, enumerable: true, configurable: true });
    if (i % 3 === 0) Object.defineProperty(object, "key" + (i + 1), { get: twice, set: setBase, enumerable: i % 2 === 0, configurable: true });
    sum += object["key" + i] + (object["key" + (i + 1)] ?? 0);
    if (i % 130 === 0 || i > 1296) kept.push(object);
  }
  note("many keys", sum);
  for (const object of kept) note("many layout", `${describe(object)} # ${orders(object)}`);
  let again = 0;
  for (let round = 0; round < 3; round++) {
    for (let i = 0; i < 300; i++) {
      const object = { base: i, extra: 1 };
      Object.defineProperty(object, "key" + i, { get: total, enumerable: true, configurable: true });
      again += object["key" + i];
    }
  }
  note("many again", again);
  // One object, more keys than a compact layout takes.
  const wide = { base: 2, extra: 3 };
  for (let i = 0; i < 70; i++) Object.defineProperty(wide, "w" + i, { get: i % 2 ? total : twice, enumerable: i % 5 !== 0, configurable: true });
  let wideSum = 0;
  for (let i = 0; i < 70; i++) wideSum += wide["w" + i];
  note("wide", `${wideSum} ${Object.keys(wide).length} ${Reflect.ownKeys(wide).length} ${Object.keys(wide).slice(-3).join()}`);
}

// The same keys in different orders: different layouts, the same properties.
{
  const forward = [], backward = [];
  for (let i = 0; i < 10; i++) {
    const a = { base: i, extra: 1 }, b = { base: i, extra: 1 };
    Object.defineProperty(a, "first", { get: total, enumerable: true, configurable: true });
    Object.defineProperty(a, "second", { get: twice, enumerable: true, configurable: true });
    Object.defineProperty(b, "second", { get: twice, enumerable: true, configurable: true });
    Object.defineProperty(b, "first", { get: total, enumerable: true, configurable: true });
    forward.push(a);
    backward.push(b);
  }
  let sum = 0;
  for (let round = 0; round < 30; round++) {
    for (let i = 0; i < 10; i++) {
      const object = (round + i) & 1 ? forward[i] : backward[i];
      sum += object.first * 3 + object.second;
    }
  }
  note("orders sum", sum);
  note("orders forward", `${describe(forward[2])} # ${orders(forward[2])}`);
  note("orders backward", `${describe(backward[2])} # ${orders(backward[2])}`);
}

// Proxies: as the target of a definition, as a descriptor and as a receiver of the reads.
{
  const log = [];
  const target = { base: 4, extra: 5 };
  const proxy = new Proxy(target, {
    defineProperty(object, key, descriptor) {
      log.push(`define ${String(key)} ${Object.keys(descriptor).join()}`);
      return Reflect.defineProperty(object, key, descriptor);
    },
    get(object, key, receiver) {
      log.push(`get ${String(key)}`);
      return Reflect.get(object, key, receiver);
    },
  });
  Object.defineProperty(proxy, "total", { get: total, enumerable: true, configurable: true });
  note("proxy target", `${proxy.total} ${target.total} ${describe(target)} ${log.join(";")}`);
  const descriptor = new Proxy({ get: twice, enumerable: true, configurable: true }, {
    get(object, key) { log.push(`field ${String(key)}`); return object[key]; },
    has(object, key) { log.push(`has ${String(key)}`); return key in object; },
  });
  log.length = 0;
  const viaProxy = { base: 6, extra: 1 };
  Object.defineProperty(viaProxy, "total", descriptor);
  note("proxy descriptor", `${viaProxy.total} ${describe(viaProxy)} ${log.join(";")}`);
  const refuse = new Proxy({}, { defineProperty() { return false; } });
  note("proxy refuse", `${attempt(() => Object.defineProperty(refuse, "x", { get: total }))} ${Reflect.defineProperty(refuse, "x", { get: total })}`);
  const inheriting = Object.create(new Proxy(getterOnly(9), {}));
  inheriting.base = 20;
  note("proxy prototype", inheriting.total);
}

// Descriptor round trips: what comes out defines the same property elsewhere.
{
  const sources = [getterOnly(3), roomy(3), wide(3), converted(3), setterOnly(3), pair(3), locked(3), several(3)];
  for (const source of sources) {
    const all = Object.getOwnPropertyDescriptors(source);
    const copy = Object.defineProperties({}, all);
    const single = {};
    for (const key of Reflect.ownKeys(source)) Object.defineProperty(single, key, Object.getOwnPropertyDescriptor(source, key));
    const same = Reflect.ownKeys(source).every(key => {
      const a = Object.getOwnPropertyDescriptor(source, key), b = Object.getOwnPropertyDescriptor(copy, key);
      return a.get === b.get && a.set === b.set && a.value === b.value && a.enumerable === b.enumerable && a.configurable === b.configurable;
    });
    note("round trip", `${same} ${describe(copy) === describe(source)} ${describe(single) === describe(source)} ${copy.total} ${JSON.stringify(Object.keys(all.total).sort())}`);
  }
  note("reflect result", [
    Reflect.defineProperty(getterOnly(1), "total", { get: twice }),
    Reflect.defineProperty(locked(1), "total", { get: twice }),
    Reflect.defineProperty(locked(1), "total", { get: total }),
    Reflect.defineProperty(Object.freeze(getterOnly(1)), "other", { get: twice }),
  ].join());
  note("invalid", attempt(
    () => Object.defineProperty(getterOnly(1), "total", { get: total, value: 1 }),
    () => Object.defineProperty(getterOnly(1), "total", { get: 5 }),
    () => Object.defineProperty(getterOnly(1), "total", 5),
    () => Object.defineProperty(getterOnly(1), "more", { set: "no" }),
  ));
}

// One hot site, sixty objects; half of them then change storage in every way there is.
{
  const objects = [];
  for (let i = 0; i < 60; i++) objects.push((i % 4 === 0 ? roomy : i % 4 === 1 ? getterOnly : i % 4 === 2 ? wide : pair)(i));
  const read = () => {
    let sum = 0;
    for (let round = 0; round < 50; round++) {
      for (let i = 0; i < objects.length; i++) {
        const value = objects[i].total;
        sum += typeof value === "number" ? value : 7;
      }
    }
    return sum;
  };
  note("hot before", read());
  const changes = [
    object => { object.fresh = 1; },
    object => { delete object.extra; },
    object => { Object.defineProperty(object, "total", { get: twice, enumerable: true, configurable: true }); },
    object => { Object.defineProperty(object, "total", { value: 3, writable: true }); },
    object => { Object.freeze(object); },
    object => { Object.defineProperty(object, "later", { get: twice, enumerable: true, configurable: true }); },
    object => { Object.setPrototypeOf(object, { inherited: 1 }); },
    object => { delete object.total; },
    object => { Object.defineProperty(object, "base", { get() { return 1000; }, enumerable: true, configurable: true }); },
    object => { object[Symbol.for("mark")] = 1; object[4] = "index"; },
    object => { for (let k = 0; k < 60; k++) object["extra" + k] = k; },
    object => { Object.assign(object, { extra: 50, another: 2 }); },
  ];
  for (let i = 0; i < objects.length; i += 2) changes[(i / 2) % changes.length](objects[i]);
  note("hot after", read());
  for (let i = 0; i < 24; i += 2) note(`hot ${i}`, describe(objects[i]).slice(0, 160));
  note("hot sibling", describe(objects[1]) + " # " + describe(objects[3]) + " # " + describe(objects[5]));
  for (let i = 1; i < objects.length; i += 4) objects[i].base += 100;
  note("hot written", read());
  note("hot fresh", [roomy(2), getterOnly(2), wide(2), pair(2)].map(describe).join(" # "));
}

console.log(lines.join("\n"));
