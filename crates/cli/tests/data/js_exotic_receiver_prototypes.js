// RUN: %tiers %s
// STDOUT-FILE: js_exotic_receiver_prototypes.out
// Ordinary [[Set]] and [[SetPrototypeOf]] on receivers with an exotic or native layout: an
// instance of a class extending Array, the builtins that keep their own properties beside a
// native payload (Map, Set, WeakMap, Date, Promise, errors, arguments, wrappers, iterators)
// and functions. The expected output is node's.
"use strict";

function show(label, f) {
    try {
        console.log(label, JSON.stringify(f()));
    } catch (e) {
        console.log(label, "throws", e.constructor.name);
    }
}

class Stack extends Array {
    peek() { return this[this.length - 1]; }
    get top() { return this.peek(); }
    set top(v) { this.push(v); }
    get readOnly() { return 1; }
}

show("array subclass: an own property shadows a method", () => {
    const s = new Stack();
    s.push(1, 2);
    s.peek = () => 9;
    return [s.peek(), Object.keys(s), s.hasOwnProperty("peek"), Stack.prototype.peek.call(s)];
});
show("array subclass: an inherited setter runs", () => {
    const s = new Stack();
    s.top = 5;
    return [s.length, s[0], s.top, Object.keys(s)];
});
show("array subclass: a getter without setter refuses", () => {
    const s = new Stack();
    s.readOnly = 2;
    return s.readOnly;
});
show("array subclass: an Array.prototype name becomes own", () => {
    const s = new Stack();
    s.push(3);
    s.map = 7;
    return [s.map, Object.keys(s), typeof Stack.prototype.map];
});
show("array subclass: hot stores of a method name", () => {
    const s = new Stack();
    s.push(1);
    let total = 0;
    for (let i = 0; i < 200; i++) {
        if (i === 100) s.peek = () => 10;
        total += s.peek();
    }
    return total;
});

class E extends Error {}

function args() { return arguments; }

const receivers = [
    ["array subclass", () => { const s = new Stack(); s.push(4, 5); return s; }],
    ["Map", () => new Map([[1, 2]])],
    ["Set", () => new Set([1])],
    ["WeakMap", () => new WeakMap()],
    ["Date", () => new Date(0)],
    ["Promise", () => Promise.resolve(1)],
    ["Error subclass", () => new E("boom")],
    ["arguments", () => args(7, 8)],
    ["String wrapper", () => new String("ab")],
    ["Number wrapper", () => new Number(3)],
    ["Map iterator", () => new Map([[1, 2]]).keys()],
];

for (const [name, make] of receivers) {
    show(name + ": setPrototypeOf", () => {
        const o = make();
        o.own = "mine";
        const before = Object.getPrototypeOf(o);
        const p = { q: 3, m() { return this.own; }, [Symbol.iterator]: function* () { yield "p"; } };
        Object.setPrototypeOf(o, p);
        return [
            Object.getPrototypeOf(o) === p, o.q, o.m(), "q" in o, o.own, [...o],
            Object.keys(o).includes("own"), before.isPrototypeOf(o),
        ];
    });
    show(name + ": __proto__ store", () => {
        const o = make();
        const p = { q: 4 };
        o.__proto__ = p;
        return [Object.getPrototypeOf(o) === p, o.q, Object.keys(o).includes("__proto__")];
    });
    show(name + ": null prototype", () => {
        const o = make();
        Object.setPrototypeOf(o, null);
        return [Object.getPrototypeOf(o), typeof o.toString, "q" in o];
    });
    show(name + ": cycle refused", () => {
        const o = make();
        const p = {};
        Object.setPrototypeOf(o, p);
        Object.setPrototypeOf(p, o);
        return "no error";
    });
    show(name + ": non-extensible refused", () => {
        const o = make();
        Object.preventExtensions(o);
        Object.setPrototypeOf(o, {});
        return "no error";
    });
    show(name + ": same prototype accepted", () => {
        const o = make();
        Object.preventExtensions(o);
        Object.setPrototypeOf(o, Object.getPrototypeOf(o));
        return "ok";
    });
}

show("arguments keep their elements", () => {
    const a = args(7, 8);
    Object.setPrototypeOf(a, { q: 1 });
    return [a[0], a[1], a.length, a.q, Array.prototype.slice.call(a)];
});
show("string wrapper keeps its characters", () => {
    const s = new String("ab");
    Object.setPrototypeOf(s, { q: 1 });
    return [s[0], s.length, s.q, typeof s.charAt];
});
show("map keeps its entries", () => {
    const m = new Map([[1, 2]]);
    Object.setPrototypeOf(m, Map.prototype);
    const p = Object.create(Map.prototype);
    p.extra = () => "extra";
    Object.setPrototypeOf(m, p);
    return [m.get(1), m.size, m.extra(), m instanceof Map];
});
show("hot method loads see a replaced prototype", () => {
    const m = new Map([[1, 2]]);
    let total = 0;
    for (let i = 0; i < 200; i++) {
        if (i === 100) Object.setPrototypeOf(m, { get() { return 10; } });
        total += m.get(1);
    }
    return total;
});
show("function __proto__ store", () => {
    const f = function () {};
    const p = { q: 5 };
    f.__proto__ = p;
    return [Object.getPrototypeOf(f) === p, f.q, Object.keys(f)];
});
