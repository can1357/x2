// RUN: %tiers %s
// STDOUT-FILE: function_kinds.out
// %GeneratorFunction%, %AsyncFunction% and %AsyncGeneratorFunction%: the [[Prototype]] of
// each function kind, the constructors and their prototypes' properties, method loads on
// every kind at one site, and `super(…)` in a derived constructor whose class was given
// another parent. The expected output is node's.
"use strict";

function show(label, f) {
    try {
        console.log(label, JSON.stringify(f()));
    } catch (e) {
        console.log(label, "throws", e.constructor.name);
    }
}

const describe = (o, key) => {
    const d = Object.getOwnPropertyDescriptor(o, key);
    return d && [typeof d.value, d.writable, d.enumerable, d.configurable];
};

const GFP = Object.getPrototypeOf(function* () {});
const AFP = Object.getPrototypeOf(async function () {});
const AGFP = Object.getPrototypeOf(async function* () {});
const GeneratorFunction = GFP.constructor;
const AsyncFunction = AFP.constructor;
const AsyncGeneratorFunction = AGFP.constructor;

show("kind prototypes", () => [
    GFP === Function.prototype, AFP === Function.prototype, AGFP === Function.prototype,
    Object.getPrototypeOf(GFP) === Function.prototype, Object.getPrototypeOf(AFP) === Function.prototype,
    Object.getPrototypeOf(AGFP) === Function.prototype, GFP === AFP, GFP === AGFP,
]);
show("every way to write each kind", () => {
    const o = { *m() {}, async n() {}, async *k() {} };
    class C { *m() {} static async s() {} async *a() {} }
    const arrow = async () => 1;
    return [
        Object.getPrototypeOf(o.m) === GFP, Object.getPrototypeOf(o.n) === AFP, Object.getPrototypeOf(o.k) === AGFP,
        Object.getPrototypeOf(C.prototype.m) === GFP, Object.getPrototypeOf(C.s) === AFP,
        Object.getPrototypeOf(C.prototype.a) === AGFP, Object.getPrototypeOf(arrow) === AFP,
        Object.getPrototypeOf(function () {}) === Function.prototype, Object.getPrototypeOf(() => 1) === Function.prototype,
        Object.getPrototypeOf(class {}) === Function.prototype,
    ];
});
show("constructors", () => [
    [GeneratorFunction.name, GeneratorFunction.length, Object.getPrototypeOf(GeneratorFunction) === Function],
    [AsyncFunction.name, AsyncFunction.length, Object.getPrototypeOf(AsyncFunction) === Function],
    [AsyncGeneratorFunction.name, AsyncGeneratorFunction.length, Object.getPrototypeOf(AsyncGeneratorFunction) === Function],
    GeneratorFunction.prototype === GFP, AsyncFunction.prototype === AFP, AsyncGeneratorFunction.prototype === AGFP,
    typeof GeneratorFunction, GeneratorFunction === Function, String(GeneratorFunction), String(Function),
    describe(GeneratorFunction, "prototype"), describe(AsyncFunction, "prototype"),
]);
show("prototype properties", () => {
    function* g() {}
    async function* ag() {}
    const GP = GFP.prototype;
    const AGP = AGFP.prototype;
    return [
        Object.getOwnPropertyNames(GFP), Object.getOwnPropertyNames(AFP), Object.getOwnPropertyNames(AGFP),
        describe(GFP, "prototype"), describe(GFP, "constructor"), describe(GFP, Symbol.toStringTag),
        describe(AFP, "constructor"), describe(AFP, Symbol.toStringTag), describe(AGFP, "prototype"),
        Object.getPrototypeOf(g.prototype) === GP, Object.getPrototypeOf(ag.prototype) === AGP,
        GP.constructor === GFP, AGP.constructor === AGFP, Object.getOwnPropertyNames(GP), Object.getOwnPropertyNames(AGP),
        describe(GP, "constructor"), Object.getOwnPropertyNames(g.prototype), g.hasOwnProperty("prototype"),
        (async function () {}).hasOwnProperty("prototype"), (async () => {}).hasOwnProperty("prototype"),
    ];
});
show("tags", () => [
    Object.prototype.toString.call(function* () {}), Object.prototype.toString.call(async function () {}),
    Object.prototype.toString.call(async function* () {}), Object.prototype.toString.call(async () => {}),
    Object.prototype.toString.call(function () {}), Object.prototype.toString.call(GFP),
    (function* () {})[Symbol.toStringTag], (function () {})[Symbol.toStringTag],
]);
show("instanceof", () => {
    function* g() {}
    async function a() {}
    async function* ag() {}
    return [
        g instanceof GeneratorFunction, g instanceof Function, g instanceof AsyncFunction, a instanceof AsyncFunction,
        a instanceof GeneratorFunction, ag instanceof AsyncGeneratorFunction, ag instanceof GeneratorFunction,
        (function () {}) instanceof GeneratorFunction, GFP instanceof Function, GeneratorFunction instanceof Function,
    ];
});
show("new GeneratorFunction", () => {
    const g = new GeneratorFunction("a", "b", "yield a; yield b; yield a + b");
    return [[...g(1, 2)], Object.getPrototypeOf(g) === GFP, g.name, g.length, typeof g.prototype, String(g)];
});
show("GeneratorFunction called", () => [...GeneratorFunction("yield 1; yield 2")()]);
show("GeneratorFunction without arguments", () => [...GeneratorFunction()()]);
show("GeneratorFunction syntax error", () => GeneratorFunction("await 1"));
show("AsyncFunction", () => {
    const f = new AsyncFunction("x", "return await x");
    return [Object.getPrototypeOf(f) === AFP, f.name, f.length, String(f), f(1) instanceof Promise, f.hasOwnProperty("prototype")];
});
show("AsyncFunction syntax error", () => AsyncFunction("yield 1"));
show("AsyncGeneratorFunction", () => {
    const f = AsyncGeneratorFunction("yield 1");
    return [Object.getPrototypeOf(f) === AGFP, f.name, String(f), typeof f().next, Object.getPrototypeOf(Object.getPrototypeOf(f.prototype)) === Object.getPrototypeOf(AGFP.prototype)];
});
show("Function is unchanged", () => {
    const f = new Function("a", "return a * 2");
    return [f(4), Object.getPrototypeOf(f) === Function.prototype, String(f), Function.name, Function.length];
});

show("methods of every kind", () => {
    function* g() { yield 1; }
    async function a() { return 2; }
    async function* ag() {}
    function plain(x) { return x; }
    return [
        g.call(null).next().value, typeof a.bind(null), typeof ag.apply, plain.call(null, 3), a.length,
        g.hasOwnProperty("call"), "call" in g, "constructor" in g, g.constructor === GeneratorFunction,
        a.constructor === AsyncFunction, plain.constructor === Function,
    ];
});
show("hot method loads across kinds", () => {
    function plain() { return 1; }
    function* gen() { yield 2; }
    async function asy() { return 3; }
    const fns = [plain, gen, asy, plain, plain];
    let total = 0;
    for (let i = 0; i < 500; i++) {
        const f = fns[i % fns.length];
        total += typeof f.call === "function" ? 1 : 0;
        total += f.constructor === Function ? 10 : 0;
        total += f.bind(null).name.length;
    }
    return total;
});
show("a kind prototype's own method shadows Function.prototype", () => {
    function plain() {}
    function* gen() {}
    const fns = [plain, plain, plain, gen];
    const out = [];
    for (let i = 0; i < 400; i++) {
        if (i === 200) GFP.describe = function () { return "gen:" + this.name; };
        const f = fns[i % 4];
        if (i >= 396) out.push(typeof f.describe === "function" ? f.describe() : "none");
    }
    delete GFP.describe;
    return [out, typeof gen.describe];
});
show("Function.prototype additions reach every kind", () => {
    Function.prototype.extra = function () { return "extra:" + this.name; };
    try {
        return [(function* g() {}).extra(), (async function a() {}).extra(), (async function* ag() {}).extra()];
    } finally {
        delete Function.prototype.extra;
    }
});
show("setPrototypeOf on a generator function", () => {
    function* g() {}
    Object.setPrototypeOf(g, { hello() { return "hi"; } });
    const changed = [g.hello(), typeof g.call, g instanceof GeneratorFunction];
    Object.setPrototypeOf(g, GFP);
    return [changed, typeof g.call, g instanceof GeneratorFunction, typeof g.hello];
});
show("inspect", () => [
    require("util").inspect(async function foo() {}), require("util").inspect(function* g() {}),
    require("util").inspect(async function* ag() {}), require("util").inspect(GeneratorFunction),
]);

AsyncGeneratorFunction("yield 4; yield 5")().next().then((r) => console.log("async generator", JSON.stringify(r)));
new AsyncFunction("x", "return await x + 1")(41).then((r) => console.log("async function", r));

// `super(…)` follows a parent `Object.setPrototypeOf` gave the derived class.
class Base { constructor() { this.who = "Base"; } }
class NewBase { constructor(x) { this.who = "NewBase"; this.x = x; } }
function OldStyle(x) { this.who = "OldStyle"; this.x = x; }

show("super calls the new parent class", () => {
    class Derived extends Base { y = 1; constructor(x) { super(x); this.z = 2; } }
    Object.setPrototypeOf(Derived, NewBase);
    const d = new Derived(7);
    return [d.who, d.x, d.y, d.z, d instanceof Base, d instanceof Derived, d instanceof NewBase,
        Object.getPrototypeOf(Derived.prototype) === Base.prototype];
});
show("default derived constructor", () => {
    class Derived extends Base {}
    Object.setPrototypeOf(Derived, NewBase);
    const d = new Derived(3);
    return [d.who, d.x];
});
show("constructor function parent", () => {
    class Derived extends Base { constructor() { super(5); } }
    Object.setPrototypeOf(Derived, OldStyle);
    const d = new Derived();
    return [d.who, d.x, d instanceof Derived];
});
show("null parent", () => {
    class Derived extends Base { constructor() { super(); } }
    Object.setPrototypeOf(Derived, null);
    return new Derived();
});
show("non-constructor parent", () => {
    class Derived extends Base { constructor() { super(); } }
    Object.setPrototypeOf(Derived, {});
    return new Derived();
});
show("back to the original parent", () => {
    class Derived extends Base {}
    Object.setPrototypeOf(Derived, NewBase);
    const first = new Derived(1).who;
    Object.setPrototypeOf(Derived, Base);
    return [first, new Derived(1).who];
});
show("hot construction across the change", () => {
    class Derived extends Base { constructor() { super(9); } }
    const seen = [];
    for (let i = 0; i < 300; i++) {
        if (i === 150) Object.setPrototypeOf(Derived, NewBase);
        const who = new Derived().who;
        if (seen[seen.length - 1] !== who) seen.push(who);
    }
    return seen;
});
show("a grandchild constructs through the reparented class", () => {
    class Middle extends Base { constructor() { super(); this.middle = true; } }
    class Leaf extends Middle {}
    Object.setPrototypeOf(Middle, NewBase);
    const leaf = new Leaf();
    return [leaf.who, leaf.middle, leaf instanceof Middle, leaf instanceof Base];
});
