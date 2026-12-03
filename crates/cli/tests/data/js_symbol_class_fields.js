// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --gc-stress %s
// STDOUT-FILE: js_symbol_class_fields.js.out

// Symbol-keyed class fields are own data properties defined on the instance (never an
// assignment through the class chain), in declaration order after the base constructor's
// stores, on instances that stay ordinary for the stores around them. The second half checks
// the result object of `Promise.withResolvers`. The expected output is node's.
"use strict";
const a = Symbol("a"), b = Symbol("b"), c = Symbol("c"), d = Symbol("d");
const show = value => typeof value === "symbol" ? value.toString() : String(value);
function describe(object) {
    return Reflect.ownKeys(object).map(key => {
        const p = Object.getOwnPropertyDescriptor(object, key);
        const kind = "value" in p ? `=${show(p.value)}` : "accessor";
        return `${show(key)}${kind}[${p.writable ? "w" : ""}${p.enumerable ? "e" : ""}${p.configurable ? "c" : ""}]`;
    }).join(" ");
}

class Base {
    #hidden = 1;
    constructor() { this[a] = 1; this[b] = false; }
    hidden() { return this.#hidden; }
}
class Plain extends Base { [c]; }
class Valued extends Base { [c] = 3; x = 4; [d] = this[c] + 1; }
class Assigned extends Base { [c]; constructor(v) { super(); this[c] = v; } }

const log = [];
class Accessors {
    get [c]() { log.push("get"); return "inherited"; }
    set [c](value) { log.push(`set ${show(value)}`); }
}
class Shadows extends Accessors { [c] = "own"; }
class ReadOnlyBase {}
Object.defineProperty(ReadOnlyBase.prototype, c, { value: "frozen", writable: false });
class ShadowsReadOnly extends ReadOnlyBase { [c] = "own"; }
class Redefines extends Base { [a] = "again"; [b]; }
class Sealed { constructor() { Object.preventExtensions(this); } }
class OnSealed extends Sealed { [c] = 1; }
class Frozen { constructor() { this[c] = 0; Object.freeze(this); } }
class OnFrozen extends Frozen { [c] = 1; }
class Returns { constructor() { return new Proxy({}, { defineProperty(target, key, p) { log.push(`trap ${show(key)}`); return Reflect.defineProperty(target, key, p); } }); } }
class OnProxy extends Returns { [c] = 1; }
class Iterable { [Symbol.iterator] = function* () { yield 1; yield 2; }; [Symbol.toStringTag] = "Tagged"; }
class Late extends Base { [c] = 1; }

function attempt(make) {
    try { return describe(make()); } catch (error) { return `${error.constructor.name}`; }
}

let last;
for (let round = 0; round < 40; round++) {
    const lines = [
        describe(new Plain()),
        describe(new Valued()),
        describe(new Assigned(round)),
        describe(new Shadows()) + ` log=${log.splice(0).join(",")}`,
        describe(new ShadowsReadOnly()),
        describe(new Redefines()),
        attempt(() => new OnSealed()),
        attempt(() => new OnFrozen()),
        describe(new OnProxy()) + ` log=${log.splice(0).join(",")}`,
        `${[...new Iterable()]} ${Object.prototype.toString.call(new Iterable())}`,
        `${new Plain().hidden()} ${c in new Plain()} ${Object.keys(new Valued())} ${JSON.stringify(new Valued())}`,
    ];
    // A member appearing on the class chain later decides assignments but not field definitions.
    if (round === 20) Object.defineProperty(Base.prototype, c, { set(value) { log.push(`late ${show(value)}`); }, configurable: true });
    const late = new Late();
    late[d] = round;
    lines.push(describe(late) + ` log=${log.splice(0).join(",")}`);
    const text = lines.join("\n");
    if (round === 0 || round === 39) console.log(text);
    else if (round > 21 && text !== last.replace(/\b\d+\b/g, match => match === String(round - 1) ? String(round) : match)) console.log("changed at", round, text);
    last = text;
}

class Sub extends Promise {}
for (const C of [Promise, Sub]) {
    let pending = 0;
    for (let i = 0; i < 40; i++) {
        const r = Promise.withResolvers.call(C);
        if (i === 39) {
            console.log(describe(r).replace(/=[^\[]*/g, ""), Object.getPrototypeOf(r) === Object.prototype, r.promise instanceof C);
            console.log(typeof r.resolve, r.resolve.length, typeof r.reject, r.reject.length, r.resolve !== r.reject);
        }
        r.extra = i;
        delete r.reject;
        pending++;
        r.promise.then(value => { if (value !== i) console.log("bad value"); if (--pending === 0) console.log(C.name, "settled"); });
        r.resolve(i);
        r.resolve(-1);
    }
}
