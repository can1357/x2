// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --gc-stress %s
// STDOUT-FILE: js_define_property_descriptors.js.out

// `Object.defineProperty` with descriptor objects of every shape, in loops hot enough to be
// compiled: literals with each subset of fields, fields inherited from the descriptor's
// prototype or from `Object.prototype`, accessor and proxy descriptors read in the spec's
// order, extra and symbol keys, descriptors that are class instances, or arrays,
// receivers made by `Object.create`, and `new Proxy` with its target and handler checks.
// The expected output is node's.
"use strict";
const out = [];
const show = p => p === undefined ? "none" : ("value" in p ? `v=${String(p.value)}` : `g=${typeof p.get} s=${typeof p.set}`) + `[${p.writable ? "w" : ""}${p.enumerable ? "e" : ""}${p.configurable ? "c" : ""}]`;
const own = (o, k) => show(Object.getOwnPropertyDescriptor(o, k));
const base = { inherited: 1, get viaGetter() { return 2; } };
const reads = [];
const logged = name => new Proxy({ value: name, enumerable: true }, {
    has(t, k) { reads.push(`has ${String(k)}`); return Reflect.has(t, k); },
    get(t, k, r) { reads.push(`get ${String(k)}`); return Reflect.get(t, k, r); },
});
class Desc { constructor(v) { this.value = v; } get enumerable() { return true; } }
const inheritedFields = Object.create({ enumerable: true, writable: true }, { value: { value: "own", enumerable: true } });
const arr = []; arr.value = "from array";
function shapes(i) {
    const o = Object.create(base);
    Object.defineProperty(o, "a", { value: i, enumerable: true });
    Object.defineProperty(o, "b", { value: i });
    Object.defineProperty(o, "c", { value: i, writable: true, enumerable: true, configurable: true });
    Object.defineProperty(o, "d", { enumerable: false, configurable: true, writable: false, value: i });
    Object.defineProperty(o, "e", { get() { return i; }, configurable: true });
    Object.defineProperty(o, "f", { set(v) {}, enumerable: true });
    Object.defineProperty(o, "g", {});
    Object.defineProperty(o, "h", { value: i, extra: 1, [Symbol.iterator]: 2, enumerable: 0, writable: "yes" });
    Object.defineProperty(o, "i", { value: undefined, enumerable: undefined, configurable: null });
    Object.defineProperty(o, "j", new Desc(i));
    Object.defineProperty(o, "k", inheritedFields);
    Object.defineProperty(o, "m", arr);
    Object.defineProperty(o, Symbol.for("s"), { value: i, enumerable: true });
    Object.defineProperty(o, 7, { value: i, enumerable: true });
    Object.defineProperty(o, "c", { value: i + 1 });
    Object.defineProperty(o, "d", { enumerable: true });
    let errors = "";
    for (const bad of [{ get() {}, value: 1 }, { get: 1 }, { set: "x" }, 1, null, undefined, "str"]) {
        try { Object.defineProperty(o, "bad", bad); errors += "-"; } catch (e) { errors += e.constructor.name[0]; }
    }
    try { Object.defineProperty(o, "b", { value: i + 1 }); errors += i === 0 ? "same?" : "-"; } catch (e) { errors += "!"; }
    return [..."abcdefghijkm", Symbol.for("s"), "7", "bad"].map(k => own(o, k)).join(" ") + ` keys=${Object.keys(o)} e=${o.e} in=${"inherited" in o} ${errors}`;
}
let last;
for (let i = 0; i < 60; i++) {
    try { last = shapes(i); } catch (error) { last = `threw ${error.constructor.name}`; }
    if (i === 0) out.push(last);
    // Fields appearing on `Object.prototype` are read by every descriptor that lacks them.
    if (i === 20) Object.prototype.enumerable = true;
    if (i === 30) Object.prototype.get = undefined;
    if (i === 45) { delete Object.prototype.enumerable; delete Object.prototype.get; }
    if (i === 19 || i === 29 || i === 44 || i === 59) out.push(`${i}: ${last}`);
}
const viaProxy = {};
Object.defineProperty(viaProxy, "p", logged("proxied"));
out.push(own(viaProxy, "p"), reads.join(","));

const target = { t: 1 }, handler = { get: (t, k) => k === "t" ? 2 : Reflect.get(t, k) };
let proxies = 0;
for (let i = 0; i < 60; i++) {
    const p = new Proxy(target, handler);
    const q = new Proxy(p, {});
    const f = new Proxy(function () { return i; }, {});
    const B = Proxy.bind(null, target);
    const b = new B(handler);
    proxies += p.t + q.t + f() + b.t + (typeof f === "function" ? 1 : 0) + (typeof p === "object" ? 1 : 0);
    for (const args of [[1, {}], [{}, null], [], [target]]) {
        try { new Proxy(...args); proxies += 1000; } catch (e) { proxies += e instanceof TypeError ? 1 : 500; }
    }
}
try { Proxy(target, handler); } catch (e) { out.push(e.constructor.name); }
out.push(proxies, Object.getPrototypeOf(new Proxy(target, handler)) === Object.prototype, new Proxy([], {}) instanceof Array);
console.log(out.join("\n"));
