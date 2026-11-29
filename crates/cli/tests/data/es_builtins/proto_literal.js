// RUN: %tiers %s
// STDOUT-FILE: proto_literal.bun.out
// Object-literal property definitions use CreateDataPropertyOrThrow: a computed
// `["__proto__"]` key defines an own data property instead of running Annex B's
// `Object.prototype.__proto__` setter, and the same holds for every property after a spread,
// a computed key or a `__proto__:` setter. Only the non-computed `__proto__: value` form
// sets the prototype.
const leaf = { a: 1 };
const g = { ["__proto__"]: leaf };
console.log(Object.hasOwn(g, "__proto__"), Object.getPrototypeOf(g) === Object.prototype, g.__proto__ === leaf);

const s = { ...{ ["__proto__"]: leaf } };
console.log(Object.hasOwn(s, "__proto__"), s.__proto__ === leaf);

const f = Object.fromEntries([["__proto__", leaf]]);
console.log(Object.hasOwn(f, "__proto__"), f.__proto__ === leaf);

const j = JSON.parse('{"__proto__": {"x": 1}}');
console.log(Object.hasOwn(j, "__proto__"), Object.getPrototypeOf(j) === Object.prototype, j.__proto__.x);

const c = structuredClone(g);
console.log(Object.hasOwn(c, "__proto__"), Object.getPrototypeOf(c) === Object.prototype, c.__proto__.a);

const p = { __proto__: leaf };
console.log(Object.hasOwn(p, "__proto__"), Object.getPrototypeOf(p) === leaf);

const k = "__proto__";
const q = { [k]: 5 };
console.log(Object.hasOwn(q, "__proto__"), q.__proto__);

// A computed `__proto__` defines an own property while the non-computed form still sets the
// prototype, whichever of the two comes first.
const other = { b: 2 };
const computedFirst = { ["__proto__"]: leaf, "__proto__": other };
console.log(Object.hasOwn(computedFirst, "__proto__"), computedFirst.__proto__ === leaf, Object.getPrototypeOf(computedFirst) === other, Object.keys(computedFirst).join(","));
const setterFirst = { __proto__: other, ["__proto__"]: leaf };
console.log(Object.hasOwn(setterFirst, "__proto__"), setterFirst.__proto__ === leaf, Object.getPrototypeOf(setterFirst) === other, Object.keys(setterFirst).join(","));

// A prototype setter a script installed must not run for a literal's own property either.
let called = 0;
Object.defineProperty(Object.prototype, "zz", { set() { called++; }, configurable: true });
const w = { ["zz"]: 1, zz: 2, ...{}, ["zz"]: 3 };
console.log(Object.hasOwn(w, "zz"), w.zz, called);
delete Object.prototype.zz;

// Every property of a mixed literal is defined, in source order.
const mixed = { ["a"]: 0, b: 1, ...{ c: 2 }, ["d"]: 3, e: 4 };
console.log(Object.keys(mixed).join(","), mixed.a, mixed.b, mixed.c, mixed.d, mixed.e);

let total = 0;
for (let i = 0; i < 2000; i++) {
	const o = { ["__proto__"]: i, ["a"]: i + 1, b: i + 2 };
	total += o["__proto__"] + o.a + o.b;
}
console.log("hot", total);

const order = [];
const record = value => (order.push(value), value);
for (const yes of [true, false]) {
	const row = {
		__proto__: { set y(_) { throw Error("inherited setter"); } },
		x: 0,
		...(record(yes) ? { y: record(1), x: record(2) } : { z: record(3) }),
		...(record(!yes) ? {} : { w: record(4) }),
		...(record(yes) ? { get a() { return record(5); } } : {}),
	};
	console.log(Object.keys(row).join(","), order.join(","));
	order.length = 0;
}
