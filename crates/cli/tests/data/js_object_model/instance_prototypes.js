// RUN: %tiers %s
// STDOUT-FILE: instance_prototypes.out
// [[SetPrototypeOf]] on JS class instances (plain classes and classes extending Map, Set,
// Date, Promise, RegExp, WeakMap, String and Error), on classes and functions (their static
// side), with private elements, super calls, inherited setters and caches that saw the old
// prototype; and own-key enumeration of the same receivers in node's order. The expected
// output is node's.
"use strict";

function show(label, f) {
    try {
        console.log(label, JSON.stringify(f()));
    } catch (e) {
        console.log(label, "throws", e.constructor.name);
    }
}

const has = (o, k) => Object.prototype.hasOwnProperty.call(o, k);

class Base { hi() { return "Base.hi"; } }
class O extends Base {
    constructor() { super(); this.a = 1; }
    m() { return "O.m"; }
    hi() { return "O>" + super.hi(); }
    get g() { return "O.g"; }
}

function proto() {
    return {
        m() { return "p.m:" + this.a; },
        q: 3,
        get pg() { return this.a * 10; },
        set w(v) { this._w = v * 2; },
        get only() { return 1; },
        toJSON() { return { json: this.a }; },
        [Symbol.toStringTag]: "PP",
        *[Symbol.iterator]() { yield this.a; yield "p"; },
    };
}

show("plain: reads follow the new prototype", () => {
    const o = new O();
    const p = proto();
    Object.setPrototypeOf(o, p);
    return [
        Object.getPrototypeOf(o) === p, o.m(), o.q, o.pg, o.a, o.g, "q" in o, "m" in o, "hi" in o,
        o instanceof O, o instanceof Base, p.isPrototypeOf(o), o.constructor === Object,
        String(o), [...o], JSON.stringify(o), has(o, "a"), has(o, "q"),
    ];
});
show("plain: stores follow the new prototype", () => {
    const o = new O();
    Object.setPrototypeOf(o, proto());
    o.w = 2;
    o.fresh = 5;
    return [o._w, o.fresh, Object.keys(o)];
});
show("plain: a getter without setter refuses", () => {
    const o = new O();
    Object.setPrototypeOf(o, proto());
    o.only = 2;
    return o.only;
});
show("plain: an inherited read-only refuses", () => {
    const o = new O();
    Object.setPrototypeOf(o, Object.defineProperty({}, "ro", { value: 1, writable: false }));
    o.ro = 2;
    return o.ro;
});
show("plain: for-in sees the new chain", () => {
    const o = new O();
    Object.setPrototypeOf(o, { x: 1, y: 2 });
    const keys = [];
    for (const k in o) keys.push(k);
    return keys;
});
show("plain: a method of the old class still runs its super", () => {
    const o = new O();
    Object.setPrototypeOf(o, { hi() { return "p.hi"; } });
    return [o.hi(), O.prototype.hi.call(o)];
});
show("plain: null prototype", () => {
    const o = new O();
    Object.setPrototypeOf(o, null);
    return [Object.getPrototypeOf(o), typeof o.m, typeof o.toString, "a" in o, o.a, Object.keys(o)];
});
show("plain: __proto__ store", () => {
    const o = new O();
    const p = proto();
    o.__proto__ = p;
    return [Object.getPrototypeOf(o) === p, o.m(), Object.keys(o)];
});
show("plain: another class's prototype", () => {
    class K { k() { return "K.k:" + this.a; } }
    const o = new O();
    Object.setPrototypeOf(o, K.prototype);
    return [o.k(), typeof o.m, o instanceof K, o instanceof O, o.constructor === K];
});
show("plain: back to its own class", () => {
    const o = new O();
    Object.setPrototypeOf(o, proto());
    Object.setPrototypeOf(o, O.prototype);
    return [o.m(), o.g, o.hi(), o instanceof O, Object.getPrototypeOf(o) === O.prototype, Object.keys(o)];
});
show("plain: the same prototype twice", () => {
    const p = proto();
    const x = new O();
    const y = new O();
    y.a = 2;
    Object.setPrototypeOf(x, p);
    Object.setPrototypeOf(y, p);
    return [x.m(), y.m(), Object.getPrototypeOf(x) === Object.getPrototypeOf(y)];
});
show("plain: many distinct prototypes", () => {
    const out = [];
    for (let i = 0; i < 12; i++) {
        const o = new O();
        Object.setPrototypeOf(o, { m() { return i; } });
        out.push(o.m());
    }
    return out;
});
show("plain: an instance as prototype", () => {
    class V { val() { return this.v; } get twice() { return this.v * 2; } }
    const x = new V();
    x.v = 1;
    const y = new V();
    y.v = 2;
    Object.setPrototypeOf(x, y);
    const z = Object.create(y);
    z.v = 3;
    return [x.val(), x.twice, z.val(), z.twice, x instanceof V];
});
show("plain: cycle through instances refused", () => {
    const x = new O();
    const y = new O();
    Object.setPrototypeOf(x, y);
    Object.setPrototypeOf(y, x);
    return "no error";
});
show("plain: cycle through a plain object refused", () => {
    const o = new O();
    const p = {};
    Object.setPrototypeOf(o, p);
    Object.setPrototypeOf(p, o);
    return "no error";
});
show("plain: itself refused", () => {
    const o = new O();
    Object.setPrototypeOf(o, o);
    return "no error";
});
show("plain: non-extensible refused", () => {
    const o = new O();
    Object.preventExtensions(o);
    return [Reflect.setPrototypeOf(o, {}), Reflect.setPrototypeOf(o, O.prototype)];
});
show("plain: frozen keeps its descriptors", () => {
    const o = new O();
    Object.defineProperty(o, "hidden", { value: 7, enumerable: false });
    Object.setPrototypeOf(o, proto());
    Object.freeze(o);
    return [o.hidden, Object.keys(o), Object.isFrozen(o), Reflect.setPrototypeOf(o, null)];
});
show("plain: hot method loads see the new prototype", () => {
    const o = new O();
    let out = "";
    for (let i = 0; i < 300; i++) {
        if (i === 150) Object.setPrototypeOf(o, { m() { return "x"; } });
        out += o.m().length;
    }
    return out.length;
});
show("plain: hot sites mixing siblings", () => {
    const a = new O();
    const b = new O();
    Object.setPrototypeOf(b, { m() { return "pp"; }, g: "pg" });
    const objs = [a, b];
    let total = 0;
    for (let i = 0; i < 400; i++) {
        const o = objs[i & 1];
        total += o.m().length + o.g.length + (o instanceof O ? 1 : 0);
    }
    return total;
});

class A1 { a() { return 1; } get g() { return 10; } }
class O1 extends A1 {}
show("reparented class prototype: hot loads miss", () => {
    const o = new O1();
    const run = () => { let s = 0; for (let i = 0; i < 300; i++) s += o.a() + o.g; return s; };
    const before = run();
    Object.setPrototypeOf(O1.prototype, { a() { return 2; }, get g() { return 20; }, set w(v) { this.ww = v * 2; } });
    const after = run();
    o.w = 2;
    return [before, after, o.ww, Object.keys(o), o instanceof A1];
});

// Private elements stay with the object whatever its prototype becomes.
class P1 {
    #x = 1;
    #m() { return "P1#m"; }
    static has(o) { return #x in o; }
    getX() { return this.#x; }
    callM() { return this.#m(); }
}
class P2 {
    #y = 2;
    static has(o) { return #y in o; }
    getY() { return this.#y; }
}
class Plain { plain() { return "Plain.plain"; } }

show("privates: to a class without them", () => {
    const o = new P1();
    Object.setPrototypeOf(o, Plain.prototype);
    return [o.plain(), P1.has(o), P1.prototype.getX.call(o), P1.prototype.callM.call(o), o instanceof P1, o instanceof Plain];
});
show("privates: from a class without them, brand check", () => {
    const o = new Plain();
    Object.setPrototypeOf(o, P1.prototype);
    return [P1.has(o), typeof o.getX, o instanceof P1];
});
show("privates: from a class without them, read", () => {
    const o = new Plain();
    Object.setPrototypeOf(o, P1.prototype);
    return o.getX();
});
show("privates: between classes with them", () => {
    const o = new P1();
    Object.setPrototypeOf(o, P2.prototype);
    return [P1.has(o), P2.has(o), P1.prototype.getX.call(o), typeof o.getY];
});
show("privates: the other class's read", () => {
    const o = new P1();
    Object.setPrototypeOf(o, P2.prototype);
    return o.getY();
});
show("privates: null and plain prototypes, then back", () => {
    const o = new P1();
    Object.setPrototypeOf(o, null);
    const whileNull = [P1.has(o), P1.prototype.getX.call(o), P1.prototype.callM.call(o)];
    Object.setPrototypeOf(o, {});
    const whilePlain = P1.has(o);
    Object.setPrototypeOf(o, P1.prototype);
    return [whileNull, whilePlain, o.getX(), o.callM(), P1.has(o), o instanceof P1];
});
show("privates: hot reads across the change", () => {
    const o = new P1();
    let total = 0;
    for (let i = 0; i < 300; i++) {
        if (i === 150) Object.setPrototypeOf(o, Plain.prototype);
        total += P1.prototype.getX.call(o) + (P1.has(o) ? 1 : 0);
    }
    return total;
});

// Builtin subclasses: the instance keeps its internal slots and own properties.
class M extends Map {}
class S extends Set {}
class D extends Date {}
class Pr extends Promise {}
class R extends RegExp {}
class W extends WeakMap {}
class St extends String {}
class E extends Error {}

const families = [
    ["plain class", () => new O(), null],
    ["Map subclass", () => new M([[1, 2]]), (o) => Map.prototype.get.call(o, 1)],
    ["Set subclass", () => new S([1]), (o) => Set.prototype.has.call(o, 1)],
    ["Date subclass", () => new D(0), (o) => Date.prototype.getTime.call(o)],
    ["Promise subclass", () => new Pr(() => {}), (o) => typeof Promise.prototype.then.call(o, () => {})],
    ["RegExp subclass", () => new R("a", "g"), (o) => RegExp.prototype.test.call(o, "a")],
    ["WeakMap subclass", () => new W(), (o) => WeakMap.prototype.has.call(o, {})],
    ["String subclass", () => new St("ab"), (o) => String.prototype.toString.call(o)],
    ["Error subclass", () => new E("boom"), (o) => o.message],
];

for (const [name, make, slot] of families) {
    show(name + ": setPrototypeOf", () => {
        const o = make();
        o.own = "mine";
        const before = Object.getPrototypeOf(o);
        const p = proto();
        Object.setPrototypeOf(o, p);
        return [
            Object.getPrototypeOf(o) === p, o.q, o.m(), "q" in o, o.own, String(o),
            Object.keys(o).includes("own"), before.isPrototypeOf(o), slot ? slot(o) : null,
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
    show(name + ": back to its class", () => {
        const o = make();
        const own = Object.getPrototypeOf(o);
        Object.setPrototypeOf(o, proto());
        Object.setPrototypeOf(o, own);
        return [Object.getPrototypeOf(o) === own, o.constructor.name, slot ? slot(o) : null];
    });
    show(name + ": own keys", () => {
        const o = make();
        o.zz = 5;
        o[2] = 1;
        o.b = 2;
        o[Symbol("s")] = 3;
        o[5] = 0;
        // Errors keep their stack properties (node: `stack`) beside `message`.
        const names = Object.getOwnPropertyNames(o)
            .filter((k) => Object.getOwnPropertyDescriptor(o, k).enumerable || k === "length" || k === "lastIndex");
        const forIn = [];
        for (const k in o) forIn.push(k);
        return [
            Object.keys(o), names, Reflect.ownKeys(o).filter((k) => typeof k === "symbol").length,
            forIn, Object.entries(o).length, has(o, "zz"), Object.getOwnPropertyDescriptor(o, "zz").enumerable,
        ];
    });
    show(name + ": own keys after setPrototypeOf", () => {
        const o = make();
        o.zz = 5;
        o[7] = 1;
        Object.setPrototypeOf(o, { inherited: 1 });
        const forIn = [];
        for (const k in o) forIn.push(k);
        return [Object.keys(o), forIn];
    });
}

show("spread and JSON of a Map subclass", () => {
    const m = new M();
    m.zz = 5;
    m[2] = 1;
    return [{ ...m }, JSON.stringify(m)];
});

// The static side: classes and functions as receivers.
class SB {
    static s() { return "SB.s:" + this.name; }
    static get sg() { return "sg:" + this.name; }
}
show("class: setPrototypeOf to another class", () => {
    class C {}
    Object.setPrototypeOf(C, SB);
    class D2 extends C {}
    return [Object.getPrototypeOf(C) === SB, C.s(), C.sg, "s" in C, D2.s(), C.name, C.prototype instanceof SB];
});
show("class: super in a static method", () => {
    class C { static t() { return "C.t>" + super.s(); } }
    Object.setPrototypeOf(C, SB);
    return C.t();
});
show("class: plain object and null", () => {
    class C { static own() { return 1; } }
    Object.setPrototypeOf(C, { s() { return "p.s"; } });
    const plain = [C.s(), typeof C.call, C.own()];
    Object.setPrototypeOf(C, null);
    return [plain, Object.getPrototypeOf(C), typeof C.s, typeof C.call, "s" in C, C.own(), C.name];
});
show("class: inherited static setter", () => {
    class C {}
    Object.setPrototypeOf(C, { set w(v) { this.ww = v * 2; } });
    C.w = 3;
    return [C.ww, has(C, "ww"), has(C, "w")];
});
show("class: hot static loads see the new parent", () => {
    class P { static s() { return 1; } }
    class C extends P {}
    let total = 0;
    for (let i = 0; i < 300; i++) {
        if (i === 150) Object.setPrototypeOf(C, { s() { return 2; } });
        total += C.s();
    }
    return total;
});
show("class: cycle refused", () => {
    class C {}
    Object.setPrototypeOf(C, SB);
    Object.setPrototypeOf(SB, C);
    return "no error";
});
show("class: non-extensible refused", () => {
    class C {}
    Object.preventExtensions(C);
    return [Reflect.setPrototypeOf(C, SB), Reflect.setPrototypeOf(C, Function.prototype)];
});
show("class: __proto__ store", () => {
    class C {}
    C.__proto__ = SB;
    return [C.s(), Object.getPrototypeOf(C) === SB];
});
show("function: setPrototypeOf", () => {
    function F() {}
    Object.setPrototypeOf(F, SB);
    const before = typeof F.call;
    Object.setPrototypeOf(F, null);
    return [before, typeof F.s, typeof F.call, Object.getPrototypeOf(F)];
});

show("key order of a plain instance", () => {
    const o = new O();
    o.b = 1;
    o[2] = 1;
    o.c = 2;
    o[Symbol("s")] = 1;
    o[1] = 0;
    return [Object.keys(o), Reflect.ownKeys(o).map(String), JSON.stringify(o)];
});
