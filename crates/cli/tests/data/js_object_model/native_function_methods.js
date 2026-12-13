// RUN: %tiers %s
// STDOUT-FILE: native_function_methods.out
// Method loads of `call`, `apply` and `bind` (and other `Function.prototype` members) on
// native functions at hot sites, with the receivers changing under them: own properties,
// a replaced `[[Prototype]]`, a changed `Function.prototype`, bound functions and natives
// taking `this` or not. The expected output is node's.
"use strict";

function show(label, f) {
    try {
        console.log(label, JSON.stringify(f()));
    } catch (e) {
        console.log(label, "throws", e.constructor.name, e.message);
    }
}

const has = Object.prototype.hasOwnProperty;
const push = Array.prototype.push;
const slice = Array.prototype.slice;
const charCodeAt = String.prototype.charCodeAt;

show("call, apply and bind on natives", () => {
    const o = { a: 1 };
    const arr = [];
    let s = 0;
    for (let i = 0; i < 300; i++) {
        s += Math.max.apply(null, [i, 3]);
        s += charCodeAt.call("abc", i % 3);
        if (has.call(o, "a")) s++;
        push.call(arr, i, i + 1);
        if (arr.length > 8) arr.length = 0;
        s += Math.abs.bind(null, -i)();
        s += slice.call(arr, 1).length;
        s += Math.min.call(undefined, i, 7);
        s += parseInt.call(null, "12", 10);
    }
    return s;
});
show("one site, many natives", () => {
    const fns = [Math.max, Math.min, Math.abs, Number, String, has, push, Math.hypot];
    const out = [];
    for (let i = 0; i < 160; i++) {
        const f = fns[i % fns.length];
        const r = f.call([], i % 5, 2);
        if (i >= 152) out.push(r);
    }
    return out;
});
show("this reaches natives taking it", () => {
    const out = [];
    for (let i = 0; i < 100; i++) {
        out.length = 0;
        out.push(slice.call("hello", 1, 3), has.call({ k: 1 }, "k"), Array.prototype.join.call([1, 2], "-"),
            Object.prototype.toString.call(null), Object.prototype.toString.call([]));
    }
    return out;
});
show("missing this", () => {
    let caught = 0;
    for (let i = 0; i < 100; i++) {
        try { has.call(null, "x"); } catch (e) { if (e instanceof TypeError) caught++; }
    }
    return [caught, Math.max.call(), Number.call(), String.call()];
});
show("bound natives", () => {
    const max = Math.max.bind(null, 50);
    const bound = has.bind({ q: 1 });
    let s = 0;
    for (let i = 0; i < 200; i++) {
        s += max.call(null, i);
        s += max.apply(null, [i, i + 1]);
        if (bound.call({}, "q")) s++;
    }
    return [s, max.name, max.length, typeof max.bind(null).call];
});
show("own call on a native", () => {
    const f = Math.floor;
    let out = [];
    for (let i = 0; i < 200; i++) {
        if (i === 100) f.call = function () { return "own"; };
        out = [f.call(null, 3.7), Math.ceil.call(null, 3.2)];
    }
    delete f.call;
    return [...out, f.call(null, 3.7)];
});
show("replaced prototype of a native", () => {
    const f = Math.round;
    let out;
    for (let i = 0; i < 200; i++) {
        if (i === 100) Object.setPrototypeOf(f, { call() { return "proto"; }, apply() { return "papply"; } });
        out = [f.call(null, 2.5), f.apply(null, [2.5]), Math.trunc.call(null, 2.5)];
    }
    return [...out, typeof f.bind];
});
show("Function.prototype changes", () => {
    const original = Function.prototype.call;
    let out = [];
    try {
        for (let i = 0; i < 200; i++) {
            if (i === 100) Function.prototype.call = function () { return "patched"; };
            out = [Math.sqrt.call(null, 16), parseFloat.call(null, "1.5")];
        }
    } finally {
        Function.prototype.call = original;
    }
    out.push(Math.sqrt.call(null, 16));
    Function.prototype.extra = function () { return "extra:" + this.name; };
    try {
        for (let i = 0; i < 50; i++) out[3] = Math.sqrt.extra();
    } finally {
        delete Function.prototype.extra;
    }
    out.push(typeof Math.sqrt.extra);
    return out;
});
show("virtual own keys", () => {
    const out = [];
    for (let i = 0; i < 100; i++) {
        out.length = 0;
        out.push(Math.max.name, Math.max.length, typeof Math.max.toString, Math.max.hasOwnProperty("call"));
    }
    return out;
});
show("apply with array-likes", () => {
    let s = 0;
    for (let i = 0; i < 200; i++) {
        s += Math.max.apply(null, { length: 2, 0: i, 1: 5 });
        s += String.fromCharCode.apply(null, [65 + (i % 3)]).charCodeAt(0);
    }
    return s;
});
show("bound name and length", () => {
    function f(a, b, c) { return [this && this.tag, a, b, c]; }
    const b1 = f.bind({ tag: "t" }, 1);
    const b2 = b1.bind(null, 2);
    const nat = Math.max.bind(null, 1, 2, 3);
    const out = [b1.name, b1.length, b2.name, b2.length, nat.name, nat.length, b2(3)];
    Object.defineProperty(f, "name", { value: "renamed" });
    Object.defineProperty(f, "length", { value: 10 });
    out.push(b1.name, b1.length, f.bind().name, f.bind(null, 1).length);
    return out;
});
show("bound own properties", () => {
    const b = parseInt.bind(null, "7");
    const before = Object.getOwnPropertyNames(b);
    const descriptor = Object.getOwnPropertyDescriptor(b, "name");
    b.extra = 1;
    const after = Object.getOwnPropertyNames(b);
    delete b.name;
    const gone = [b.name, Object.hasOwn(b, "name"), "name" in b];
    Object.defineProperty(b, "length", { value: 9 });
    return [before, descriptor, after, gone, b.length, b(10), Object.getPrototypeOf(b) === Function.prototype];
});
show("bound name read late", () => {
    function g() {}
    const b = g.bind();
    Object.defineProperty(g, "name", { value: "later" });
    const c = b.bind();
    Object.defineProperty(b, "name", { value: "own" });
    return [b.name, c.name, c.bind().name, c.length];
});
show("hot bind", () => {
    function add(a, b) { return a + b; }
    let s = 0;
    for (let i = 0; i < 300; i++) {
        s += add.bind(null, i)(1);
        s += Math.abs.bind(null, -i)();
        if (i === 150) s += add.bind(null, 1).length;
    }
    return s;
});
show("hot bound calls", () => {
    "use strict";
    function who(a, b) { return [this === undefined ? "u" : this.tag, a, b]; }
    const arrow = (a, b) => a * 10 + (b ?? 0);
    class K { constructor() { this.tag = "k"; } m(a) { return this.tag + a; } }
    const k = new K();
    const fixed = who.bind({ tag: "f" }, 1);
    const out = [];
    let s = 0;
    for (let i = 0; i < 300; i++) {
        if (i === 150) Object.defineProperty(who, "name", { value: "renamed" });
        const r = who.bind({ tag: "t" + (i % 3) }, i)(i + 1);
        s += r[1] + r[2];
        s += arrow.bind(null, i)(2);
        s += k.m.bind(k)(i).length;
        s += fixed(i)[2];
        if (i % 100 === 0) out.push(r[0], who.bind(null).name, fixed.name);
    }
    out.push(s, who.bind(undefined, 1, 2)(3), K.prototype.m.bind({ tag: "o" }, "x")());
    return out;
});
