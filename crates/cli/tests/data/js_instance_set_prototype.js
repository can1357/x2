// RUN: %tiers %s
// STDOUT-FILE: js_instance_set_prototype.out
// Object.setPrototypeOf, Reflect.setPrototypeOf and __proto__ on class instances, open
// classes' (EventEmitter, Readable) included: the instance keeps its own state and native
// behavior, only [[Prototype]] changes, and every lookup, store, method call and
// instanceof follows the new chain.
const { EventEmitter } = require("node:events");
const { Readable } = require("node:stream");

const show = (label, f) => {
    try {
        console.log(label, f());
    } catch (error) {
        console.log(label, "throws", error.constructor.name, error.message);
    }
};
const own = (object) => Object.keys(object).join();

// A plain JS class instance to an object literal, then back.
class A { m() { return "A"; } }
const a = new A();
a.field = 1;
show("plain", () => {
    Object.setPrototypeOf(a, { m() { return "literal"; } });
    return [a.m(), a instanceof A, a.field, own(a)].join(" ");
});
show("plain back", () => {
    Object.setPrototypeOf(a, A.prototype);
    return [a.m(), a instanceof A, Object.getPrototypeOf(a) === A.prototype].join(" ");
});

// A method call site that cached EventEmitter's emit sees the new chain.
function emitMany(emitter) {
    let answered = 0;
    for (let i = 0; i < 100; i++) if (emitter.emit("x", i)) answered++;
    return answered;
}
const e = new EventEmitter();
let sum = 0;
e.on("x", (value) => { sum += value; });
show("emitter cached", () => emitMany(e) + " " + sum);
show("emitter to literal", () => {
    Object.setPrototypeOf(e, { emit(type) { return type === "x" && false; } });
    return [emitMany(e), sum, e instanceof EventEmitter, typeof e.on, own(e)].join(" ");
});
show("emitter fields", () => e._eventsCount + " " + typeof e._events.x);
show("emitter native on its fields", () => {
    EventEmitter.prototype.emit.call(e, "x", 1000);
    return sum;
});

// A mixin: an object inheriting from EventEmitter.prototype with its own members.
const mixin = Object.create(EventEmitter.prototype);
mixin.describe = function () { return `${this._eventsCount} listener(s)`; };
Object.defineProperty(mixin, "flag", {
    get() { return this._flag ?? "unset"; },
    set(value) { this._flag = `set:${value}`; },
    configurable: true,
});
const m = new EventEmitter();
m.on("y", () => {});
show("mixin", () => {
    Object.setPrototypeOf(m, mixin);
    return [m.describe(), m instanceof EventEmitter, Object.getPrototypeOf(m) === mixin, m.listenerCount("y"), m.emit("y")].join(" ");
});
show("mixin setter", () => {
    m.flag = 7;
    return [m.flag, own(m)].join(" ");
});
show("mixin for-in", () => {
    const keys = [];
    for (const key in m) if (key === "describe" || key === "flag") keys.push(key);
    return keys.join();
});
show("mixin shared", () => {
    const other = new EventEmitter();
    Object.setPrototypeOf(other, mixin);
    return [other.describe(), Object.getPrototypeOf(other) === Object.getPrototypeOf(m)].join(" ");
});

// Another class's prototype: the instance answers to it.
class Loud extends EventEmitter { shout() { return "loud"; } }
const l = new EventEmitter();
show("to subclass prototype", () => {
    Object.setPrototypeOf(l, Loud.prototype);
    return [l.shout(), l instanceof Loud, l instanceof EventEmitter].join(" ");
});
class Unrelated { hello() { return "hello"; } }
show("to unrelated class", () => {
    const u = new EventEmitter();
    Object.setPrototypeOf(u, Unrelated.prototype);
    return [u.hello(), u instanceof Unrelated, u instanceof EventEmitter, own(u)].join(" ");
});

// null, __proto__, Reflect, refusals.
show("null", () => {
    const n = new EventEmitter();
    Object.setPrototypeOf(n, null);
    return [Object.getPrototypeOf(n), typeof n.emit, own(n)].join(" ");
});
show("__proto__ setter", () => {
    const p = new EventEmitter();
    p.__proto__ = { tag: "proto" };
    return [p.tag, Object.getPrototypeOf(p).tag, own(p)].join(" ");
});
show("__proto__ on plain instance", () => {
    const p = new A();
    p.__proto__ = { tag: "plain" };
    return [p.tag, own(p)].join(" ");
});
show("Reflect", () => Reflect.setPrototypeOf(new EventEmitter(), {}));
show("Reflect refused", () => Reflect.setPrototypeOf(Object.preventExtensions(new EventEmitter()), {}));
show("not extensible", () => Object.setPrototypeOf(Object.preventExtensions(new EventEmitter()), {}));
show("not extensible, same prototype", () => {
    const fixed = Object.preventExtensions(new EventEmitter());
    return Object.setPrototypeOf(fixed, EventEmitter.prototype) === fixed;
});
show("cycle", () => {
    const base = Object.create(EventEmitter.prototype);
    const x = new EventEmitter();
    Object.setPrototypeOf(x, base);
    Object.setPrototypeOf(base, x);
});
show("cycle direct", () => {
    const x = new EventEmitter();
    Object.setPrototypeOf(x, Object.create(x));
});

// A stream keeps working with an inheriting prototype.
const r = new Readable({ read() {} });
Object.setPrototypeOf(r, Object.create(Readable.prototype));
const chunks = [];
r.on("data", (chunk) => chunks.push(chunk.toString()));
r.on("end", () => console.log("stream", chunks.join(""), r instanceof Readable));
r.push("a");
r.push("b");
r.push(null);
