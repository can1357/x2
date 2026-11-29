// RUN: %tiers %s
// STDOUT-FILE: symbols.bun.out
const t = (n, f) => { try { console.log(n, String(f())); } catch (e) { console.log(n, "THROW", e.name, e.message); } };
class A { static [Symbol.hasInstance](x) { return x === 1; } }
t("hasInstance", () => 1 instanceof A);
t("hasInstance object", () => ({}) instanceof { [Symbol.hasInstance]: () => 1 });
t("toPrimitive", () => { const o = { [Symbol.toPrimitive](h) { return h; } }; return `${o}` + (o + "") + (+{ [Symbol.toPrimitive]() { return 5; } }); });
t("toStringTag", () => Object.prototype.toString.call({ [Symbol.toStringTag]: "Foo" }));
t("proto toString", () => Symbol.prototype.toString.call(Symbol("q")));
t("proto toString bad", () => Symbol.prototype.toString.call(1));
t("proto valueOf bad", () => Symbol.prototype.valueOf.call({}));
t("description bad", () => Object.getOwnPropertyDescriptor(Symbol.prototype, "description").get.call(1));
t("toPrimitive method", () => Symbol.prototype[Symbol.toPrimitive].call(Symbol("a"), "x").toString());
t("getPrototypeOf", () => Object.getPrototypeOf(Symbol()) === Symbol.prototype);
t("tag", () => Symbol.prototype[Symbol.toStringTag]);
t("object toString", () => Object.prototype.toString.call(Symbol()));
t("inherit", () => { Symbol.prototype.zz = 3; return Symbol().zz; });
t("description", () => [Symbol().description, Symbol("").description, Symbol("x").description].join("|"));
t("keyFor", () => Symbol.keyFor(Symbol.for("k")));
let hits = 0;
for (let i = 0; i < 300; i++) hits += (1 instanceof A) + (i instanceof A);
console.log("hot", hits);
