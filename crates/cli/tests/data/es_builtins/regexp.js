const t = (n, f) => { try { console.log(n, JSON.stringify(f())); } catch (e) { console.log(n, "THROW", e.name); } };
const desc = (re) => Object.getOwnPropertyDescriptor(re, "lastIndex");
t("lastIndex own", () => { const r = /a/g; return [desc(r), Reflect.ownKeys(r), Object.getOwnPropertyNames(r), Object.keys(r), r.hasOwnProperty("lastIndex"), "lastIndex" in r]; });
t("lastIndex store", () => { const r = /a/g; r.lastIndex = 3; return [r.lastIndex, desc(r), r.test("aaaa"), r.lastIndex]; });
t("expando", () => { const r = /a/g; r.lastIndex = 2; r.foo = 1; return [Object.keys(r), Reflect.ownKeys(r), r.lastIndex, desc(r), r.test("aaa"), r.lastIndex]; });
t("non-writable exec", () => { const r = /a/g; Object.defineProperty(r, "lastIndex", { writable: false }); return [desc(r), r.exec("a")]; });
t("non-writable test miss", () => { const r = /a/g; Object.defineProperty(r, "lastIndex", { writable: false }); return r.test("b"); });
t("non-writable sticky", () => { const r = /a/y; Object.defineProperty(r, "lastIndex", { writable: false, value: 0 }); return r.exec("b"); });
t("non-writable plain", () => { const r = /a/; Object.defineProperty(r, "lastIndex", { writable: false, value: 0 }); return r.exec("a")[0]; });
t("redefine enumerable", () => Object.defineProperty(/a/g, "lastIndex", { enumerable: true }));
t("frozen", () => { const r = Object.freeze(/x/g); return [Object.isFrozen(r), desc(r), r.exec("x")]; });
t("sealed", () => { const r = Object.seal(/m/g); return [Object.isSealed(r), r.test("m"), r.lastIndex]; });
t("not extensible", () => { const r = Object.preventExtensions(/w/g); return [Object.isExtensible(r), r.test("w"), r.lastIndex]; });
t("valueOf lastIndex", () => { const log = []; const r = /a/; r.lastIndex = { valueOf() { log.push("valueOf"); return 0; } }; return [r.test("a"), log]; });
t("literal identity", () => { const lit = () => /z/g; const a = lit(); a.lastIndex = 9; return [lit().lastIndex, lit() === lit(), a.lastIndex]; });
t("clone", () => { const r = /q/gi; r.lastIndex = 5; const c = structuredClone(r); return [String(c), c.lastIndex, Reflect.ownKeys(c)]; });
t("subclass", () => { class R extends RegExp { constructor(s) { super(s, "g"); this.extra = 1; } } const r = new R("b"); return [r.lastIndex, r.test("abc"), r.lastIndex]; });

// The String methods skip the Symbol.* lookups for a plain RegExp while nothing defines them;
// these definitions come after the warm-up, so a stale answer would show.
let acc = 0;
const words = ["anthropic-claude", "open.ai", "x_y z", "gpt-5.6-terra"];
for (let i = 0; i < 300; i++) {
  const w = words[i % words.length];
  acc += w.split(/[-_\s.]+/).length + (w.match(/(\d+)\.(\d+)/)?.[1] ?? "").length + w.replace(/-/, "+").length + w.search(/\./) + Number(/a/.test(w));
}
console.log("warm", acc);
const own = /-/;
own[Symbol.split] = function (s) { return ["own split", s]; };
t("own Symbol.split", () => "a-b".split(own));
t("plain after own", () => "a-b".split(/-/));
const saved = {};
for (const name of ["match", "replace", "search", "split"]) {
  const key = Symbol[name];
  saved[name] = RegExp.prototype[key];
  RegExp.prototype[key] = function (s) { return "custom " + name + " " + s; };
}
t("proto match", () => "a-b".match(/-/));
t("proto replace", () => "a-b".replace(/-/, "+"));
t("proto search", () => "a-b".search(/-/));
t("proto split", () => "a-b".split(/-/));
for (const name of ["match", "replace", "search", "split"]) RegExp.prototype[Symbol[name]] = saved[name];
t("restored", () => ["a-b".match(/-/)[0], "a-b".replace(/-/, "+"), "a-b".search(/-/), "a-b".split(/-/)]);
RegExp.prototype[Symbol.split] = function () { return "again"; };
t("again", () => "a-b".split(/-/));
RegExp.prototype[Symbol.split] = saved.split;
t("split edges", () => ["".split(/x/), "".split(/(?:)/), "abc".split(/(?:)/), "a,b,".split(/,/), "a1b22c".split(/(\d)+/), "aXbxc".split(/x/i), "ab".split(/$/), "abc".split(/(?=b)/), "\u{1F600}x".split(/(?:)/u).length, "a-b-c".split(/-/, 2)]);
for (let i = 0; i < 300; i++) {
  const w = words[i % words.length];
  acc += w.split(/[-_\s.]+/).length + w.replace(/-/, "+").length + w.search(/\./) + Number(/a/g.test(w));
}
console.log("hot", acc);
