// RUN: %tiers %s
// STDOUT: field v|field g|field ro field computed v,g,ro,computed,__proto__ 0
// STDOUT: true own __proto__
// STDOUT: assigned 0
// STDOUT: TypeError
// STDOUT: 2 true 0
// STDOUT: true true true base getter method
// STDOUT: own true method
// STDOUT: early own early child own 0
// STDOUT: updated own 0
// STDOUT: accessor 1 0
// STDOUT: true accessor true accessor
// Own properties against the members an instance inherits from its class: fields define
// (never run a base's setter or obey its getter), `delete` only removes own properties, and
// an accessor added to a prototype after instances took own values leaves those values.
const log = [];
class Base {
    get v() { return "base getter"; }
    set v(x) { log.push(`setter ${x}`); }
    get g() { return "base only getter"; }
    m() { return "method"; }
}
Object.defineProperty(Base.prototype, "ro", { value: "read-only", writable: false });
class Fields extends Base {
    v = "field v";
    g = "field g";
    ro = "field ro";
    ["comp" + "uted"] = "field computed";
    __proto__ = "own __proto__";
    static s = "static field";
}
function read(o, n) {
    let last;
    for (let i = 0; i < n; i++) last = o.v + "|" + o.g + "|" + o.ro;
    return last;
}
const fields = new Fields();
console.log(read(fields, 50), fields.computed, Object.keys(fields).join(), log.length);
console.log(Object.getPrototypeOf(fields) === Fields.prototype, Object.getOwnPropertyDescriptor(fields, "__proto__").value);
fields.v = "assigned";
console.log(fields.v, log.length);

class Frozen { constructor() { Object.preventExtensions(this); } }
class Late extends Frozen { x = 1; }
try { new Late(); console.log("no error"); } catch (e) { console.log(e.constructor.name); }

class StaticBase { static set s(x) { log.push("static setter"); } }
class StaticChild extends StaticBase { static s = 2; }
console.log(StaticChild.s, Object.hasOwn(StaticChild, "s"), log.length);

const plain = new Base();
console.log(delete plain.v, delete plain.m, delete plain.missing, plain.v, plain.m());
Object.defineProperty(plain, "m", { value: () => "own", writable: true, enumerable: true, configurable: true });
console.log(plain.m(), delete plain.m, plain.m());

class Patched { constructor(w) { this.w = w; } }
class PatchedChild extends Patched {}
const early = new Patched("early own");
const earlyChild = new PatchedChild("early child own");
Object.defineProperty(Patched.prototype, "w", {
    get() { return "accessor"; },
    set(x) { log.push(`late setter ${x}`); },
    configurable: true,
});
function readW(o, n) {
    let last;
    for (let i = 0; i < n; i++) last = o.w;
    return last;
}
console.log(readW(early, 50), readW(earlyChild, 50), log.length);
early.w = "updated own";
console.log(early.w, log.length);
const later = new Patched("ignored");
console.log(later.w, log.length, Object.keys(later).length);
console.log(delete early.w, readW(early, 50), delete later.w, later.w);
