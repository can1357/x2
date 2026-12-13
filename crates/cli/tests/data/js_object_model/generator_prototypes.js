// RUN: %tiers %s
// STDOUT-FILE: generator_prototypes.out
// A generator object's [[Prototype]] is its function's `prototype` when it is created
// (`%GeneratorPrototype%` when that is not an object), for generators and async generators,
// with method loads at hot sites before and after the prototypes change. The expected
// output is node's.
"use strict";

function show(label, f) {
    try {
        console.log(label, JSON.stringify(f()));
    } catch (e) {
        console.log(label, "throws", e.constructor.name);
    }
}

const GP = Object.getPrototypeOf(function* () {}).prototype;
const AGP = Object.getPrototypeOf(async function* () {}).prototype;

show("identity", () => {
    function* g() { yield 1; }
    const it = g();
    return [
        Object.getPrototypeOf(it) === g.prototype, Object.getPrototypeOf(g.prototype) === GP,
        g.prototype.isPrototypeOf(it), it instanceof g, GP.isPrototypeOf(it), Object.getPrototypeOf(it) === GP,
    ];
});
show("identity before the prototype is read", () => {
    function* g() {}
    const it = g();
    const proto = Object.getPrototypeOf(it);
    return [proto === g.prototype, Object.getOwnPropertyNames(proto), Object.getPrototypeOf(proto) === GP];
});
show("each function has its own prototype", () => {
    function* a() {}
    function* b() {}
    const make = () => function* () {};
    const c = make();
    const d = make();
    return [Object.getPrototypeOf(a()) === Object.getPrototypeOf(b()), Object.getPrototypeOf(c()) === Object.getPrototypeOf(d()),
        Object.getPrototypeOf(a()) === Object.getPrototypeOf(a())];
});
show("additions to the function's prototype", () => {
    function* g() { yield 1; yield 2; }
    const before = g();
    g.prototype.sum = function () { let s = 0; for (const x of this) s += x; return s; };
    return [before.sum(), g().sum(), "sum" in g(), typeof (function* () {})().sum];
});
show("own next shadows Generator.prototype.next", () => {
    function* g() { yield 1; }
    g.prototype.next = function () { return { value: "mine", done: false }; };
    const it = g();
    return [it.next().value, GP.next.call(it).value, g().next().done];
});
show("own Symbol.iterator drives for-of", () => {
    function* g() { yield "never"; }
    g.prototype[Symbol.iterator] = function () { return ["a", "b"][Symbol.iterator](); };
    const out = [];
    for (const x of g()) out.push(x);
    return out;
});
show("reassigned prototype", () => {
    function* g() { yield 1; }
    const old = g();
    const oldProto = g.prototype;
    const fresh = { tag: "fresh" };
    g.prototype = fresh;
    const young = g();
    return [
        Object.getPrototypeOf(old) === oldProto, Object.getPrototypeOf(young) === fresh, young.tag, old.tag,
        typeof young.next, typeof old.next, old.next().value,
    ];
});
show("non-object prototype", () => {
    function* g() { yield 2; }
    g.prototype = 5;
    const it = g();
    return [Object.getPrototypeOf(it) === GP, it.next().value];
});
show("null prototype", () => {
    function* g() {}
    g.prototype = null;
    return Object.getPrototypeOf(g()) === GP;
});
show("prototype changed twice", () => {
    function* g() {}
    const first = g();
    const p1 = {};
    const p2 = {};
    g.prototype = p1;
    const second = g();
    g.prototype = p2;
    const third = g();
    return [Object.getPrototypeOf(first) === Object.getPrototypeOf(g.prototype), Object.getPrototypeOf(second) === p1,
        Object.getPrototypeOf(third) === p2, Object.getPrototypeOf(first) === p1];
});
show("prototype descriptor", () => {
    function* g() {}
    const d = Object.getOwnPropertyDescriptor(g, "prototype");
    return [d.writable, d.enumerable, d.configurable, Reflect.deleteProperty(g, "prototype")];
});
show("setPrototypeOf on a generator object", () => {
    function* g() { yield 1; }
    const it = g();
    Object.setPrototypeOf(it, { next() { return { value: 9, done: true }; } });
    const changed = it.next();
    Object.setPrototypeOf(it, g.prototype);
    return [changed, it.next(), Object.getPrototypeOf(it) === g.prototype];
});
show("generator methods", () => {
    class C { *items() { yield 1; } *[Symbol.iterator]() { yield 2; } }
    const o = { *gen() { yield 3; } };
    const c = new C();
    return [Object.getPrototypeOf(c.items()) === C.prototype.items.prototype,
        Object.getPrototypeOf(c[Symbol.iterator]()) === C.prototype[Symbol.iterator].prototype,
        Object.getPrototypeOf(o.gen()) === o.gen.prototype, [...c]];
});
show("hot next across functions and changes", () => {
    function* a() { while (true) yield 1; }
    function* b() { while (true) yield 2; }
    const its = [a(), b(), a()];
    let total = 0;
    for (let i = 0; i < 600; i++) {
        if (i === 200) b.prototype.next = function () { return { value: 100, done: false }; };
        if (i === 400) delete b.prototype.next;
        total += its[i % 3].next().value;
    }
    return total;
});
show("hot next after the prototype is read", () => {
    function* g() { let i = 0; while (true) yield i++; }
    const it = g();
    let total = 0;
    for (let i = 0; i < 400; i++) {
        if (i === 150) Object.getPrototypeOf(it);
        if (i === 300) g.prototype.next = function () { return { value: 1000, done: false }; };
        total += it.next().value;
    }
    return total;
});
show("hot for-of over generators", () => {
    function* range(n) { for (let i = 0; i < n; i++) yield i; }
    let total = 0;
    for (let round = 0; round < 50; round++) {
        if (round === 25) range.prototype.extra = 1;
        for (const x of range(20)) total += x;
    }
    return total;
});

async function* ag() { yield 1; }
show("async generator identity", () => [
    Object.getPrototypeOf(ag()) === ag.prototype, Object.getPrototypeOf(ag.prototype) === AGP,
    typeof ag().next, ag() instanceof ag,
]);
ag.prototype.label = function () { return "label"; };
show("async generator additions", () => [ag().label(), typeof ag()[Symbol.asyncIterator]]);
(async () => {
    async function* nums() { yield 1; yield 2; }
    const out = [];
    for await (const x of nums()) out.push(x);
    const it = nums();
    out.push((await it.next()).value);
    nums.prototype = { next: async () => ({ value: "replaced", done: false }) };
    out.push((await nums().next()).value);
    out.push((await it.next()).value);
    console.log("async generators", JSON.stringify(out));

    // Objects made before their function's prototype was first read.
    async function* early() { let i = 0; while (true) yield i++; }
    const before = early();
    let total = 0;
    for (let i = 0; i < 300; i++) {
        if (i === 100) Object.getPrototypeOf(before);
        if (i === 200) early.prototype.next = async function () { return { value: 1000, done: false }; };
        total += (await before.next()).value;
    }
    const proto = early.prototype;
    console.log("async generators made early", JSON.stringify([
        total, Object.getPrototypeOf(before) === proto, "next" in before, Object.hasOwn(proto, "next"),
        (await early().next()).value,
    ]));
    delete proto.next;
    Object.setPrototypeOf(before, { next: async () => ({ value: "set", done: true }) });
    console.log("async generator setPrototypeOf", JSON.stringify([(await before.next()).value, (await early().next()).value]));
})();
