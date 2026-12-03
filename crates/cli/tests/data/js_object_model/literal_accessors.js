// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// STDOUT-FILE: literal_accessors.out
// Object literals mixing data, methods and accessors: key order, attributes, the halves of
// each accessor, the receiver of a getter, and every member kind that changes how a literal
// is built (duplicates, kind changes, numeric keys, computed keys, spreads, `__proto__`).
const log = [];
const show = (label, object) => {
  const parts = Reflect.ownKeys(object).map(key => {
    const d = Object.getOwnPropertyDescriptor(object, key);
    const flags = (d.enumerable ? "e" : "-") + (d.configurable ? "c" : "-") + ("writable" in d ? (d.writable ? "w" : "-") : "a");
    const body = "value" in d
      ? (typeof d.value === "function" ? `fn:${d.value.name}` : JSON.stringify(d.value))
      : `get:${d.get ? d.get.name : d.get} set:${d.set ? d.set.name : d.set}`;
    return `${String(key)}[${flags}] ${body}`;
  });
  log.push(`${label}: ${parts.join(", ")} | keys=${Object.keys(object)} | json=${JSON.stringify(object, (key, value) => key === "self" ? undefined : value)}`);
};
const tick = (trace, name, value) => (trace.push(name), value);

function mixed(i) {
  const trace = [];
  let stored = i;
  const object = {
    a: tick(trace, "a", i),
    get b() { return stored * 2; },
    c: () => this,
    method() { return this.a + 1; },
    set b(value) { stored = value; },
    get self() { return this; },
    d: tick(trace, "d", "x"),
    set only(value) { stored = -value; },
    async am() { return 1; },
    *gen() { yield this.a; },
    e: tick(trace, "e", [i]),
  };
  return { object, trace };
}

function kinds(i) {
  return [
    ["get-then-get", { get a() { return 1; }, x: i, get a() { return 2; } }],
    ["get-set-get", { get a() { return 1; }, set a(v) {}, get a() { return 3; } }],
    ["data-then-get", { a: i, b: 1, get a() { return 4; } }],
    ["get-then-data", { get a() { return 5; }, b: 1, a: i }],
    ["get-data-set", { get a() { return 6; }, a: i, set a(v) {} }],
    ["method-then-get", { a() {}, get a() { return 7; } }],
    ["numeric", { b: 1, get 2() { return "two"; }, 1: "one", set 2(v) {}, a: i, get "3"() { return 3; } }],
    ["proto-accessor", { get __proto__() { return "own"; }, x: i }],
    ["proto-setter", { get a() { return 8; }, __proto__: { inherited: 1 }, set a(v) {}, b: i }],
    ["proto-shorthand-after", { get a() { return 9; }, ["__proto__"]: i, get c() { return 10; } }],
    ["computed", { get a() { return 11; }, ["b" + i % 2]: 1, get ["c" + i % 2]() { return 12; }, set a(v) {} }],
    ["symbol", { get [Symbol.toStringTag]() { return "T"; }, get a() { return 13; }, [Symbol.iterator]: null }],
    ["spread-after", { get a() { return 14; }, b: 1, ...{ a: i, c: 2 } }],
    ["spread-before", { ...{ a: i, c: 2 }, get a() { return 15; }, set c(v) {} }],
    ["spread-getter-source", { x: 0, ...{ get a() { return i; }, b: 2 }, get x() { return 16; } }],
    ["spread-dynamic", { get a() { return 17; }, ...(i % 2 ? { a: 1 } : null), get z() { return 18; } }],
    ["only-accessors", { get a() { return 19; }, set b(v) {}, get c() { return 20; }, set c(v) {} }],
    ["strings", { get "quoted key"() { return 21; }, "plain": i, set "quoted key"(v) {} }],
  ];
}

function wide(i) {
  // More accessors than one definition step takes, between data members.
  return {
    d0: i,
    get a0() { return 0; }, get a1() { return 1; }, get a2() { return 2; }, get a3() { return 3; },
    get a4() { return 4; }, get a5() { return 5; }, get a6() { return 6; }, get a7() { return 7; },
    d1: i + 1,
    get a8() { return 8; }, get a9() { return 9; }, get a10() { return 10; }, get a11() { return 11; },
    get a12() { return 12; }, get a13() { return 13; }, get a14() { return 14; }, get a15() { return 15; },
    get a16() { return 16; }, set a17(v) {}, get a18() { return 18; }, set a0(v) {},
    d2: i + 2,
    get a19() { return this.d2; },
  };
}

function observe(i) {
  const { object, trace } = mixed(i);
  const before = object.b;
  object.b = i + 10;
  object.only = 3;
  const derived = Object.create(object);
  derived.a = 100;
  const frozen = Object.isFrozen(object) || Object.isSealed(object) || !Object.isExtensible(object);
  Object.defineProperty(object, "b", { get() { return "redefined"; } });
  delete object.self;
  object.late = 1;
  return [trace.join(""), before, object.b, object.method(), derived.method(), derived.self === derived,
    object.c() === this, frozen, [...object.gen()], Object.keys(object).join()].join(" ");
}

let last = "";
for (let i = 0; i < 60; i++) {
  const lines = [];
  const { object } = mixed(i);
  const swap = log.length;
  show("mixed", object);
  for (const [label, value] of kinds(i)) show(label, value);
  show("wide", wide(i));
  lines.push(...log.splice(swap), `observe: ${observe(i)}`, `wide19: ${wide(i).a19} ${wide(i).a16}`);
  const text = lines.join("\n");
  if (i < 2 || i === 59) console.log(`--- ${i}\n${text}`);
  // Every iteration prints the same as iteration `i % 2` up to the values of `i`.
  last = text;
}
const getter = Object.getOwnPropertyDescriptor(mixed(1).object, "b");
console.log(typeof getter.get, typeof getter.set, getter.get.name, getter.set.name, getter.get.length, getter.set.length);
console.log(Object.getPrototypeOf(mixed(1).object) === Object.prototype, "prototype" in getter.get);
console.log(JSON.stringify(Object.entries({ get a() { return 1; }, b: 2, set c(v) {} })));
console.log(JSON.stringify([Object.assign({}, { get a() { return 1; }, b: 2 }), { ...{ get a() { return 1; }, b: 2 } }]));
const proxied = new Proxy({ get a() { return this === proxied; }, b: 1 }, {});
console.log(proxied.a, Object.keys(proxied).join());
