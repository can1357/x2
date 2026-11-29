// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: spread.out
const out = [];
const show = (label, o) => out.push(label + " " + JSON.stringify(Object.getOwnPropertyNames(o)) + " " + JSON.stringify(o) + " syms=" + Object.getOwnPropertySymbols(o).map(String).join(",") + " frozen=" + Object.isFrozen(o) + " ext=" + Object.isExtensible(o));
const tag = Symbol("tag"), vis = Symbol("vis");
const wide = (n) => Object.fromEntries(Array.from({ length: n }, (_, i) => ["k" + i, i]));
for (const n of [3, 8, 9, 20]) {
  const t = wide(n); Object.defineProperty(t, tag, { value: 1, writable: true, configurable: true });
  show("tagged" + n, { ...t }); show("tagged+after" + n, { ...t, extra: 1 }); show("before+tagged" + n, { a: 0, ...t });
  const { k0, k2, ...r } = t; show("rest tagged" + n, r);
  const f = Object.freeze(wide(n)); const c = { ...f }; c.k1 = "w"; c.newkey = 2; show("frozen copy" + n, c);
  const { k1, ...rf } = f; rf.k3 = "w"; show("rest frozen" + n, rf);
  const h = wide(n); Object.defineProperty(h, "hid", { value: 9, enumerable: false }); h.after = 1; show("hidden string" + n, { ...h });
  const s = wide(n); s[vis] = "v"; Object.defineProperty(s, tag, { value: 1 }); const cs = { ...s }; show("visible symbol" + n, cs); out.push("vis copied " + cs[vis] + " tag " + String(cs[tag]));
  const g = wide(n); Object.defineProperty(g, tag, { value: 1 }); Object.defineProperty(g, "get", { get() { return "got"; }, enumerable: true }); show("getter" + n, { ...g });
  const sealed = Object.seal(wide(n)); const cc = { ...sealed }; delete cc.k0; show("sealed copy" + n, cc);
}
const idx = { b: 1, 2: "two", a: 3, 1: "one" }; Object.defineProperty(idx, tag, { value: 0 }); show("index keys", { ...idx });
const many = []; for (let i = 0; i < 300; i++) { const o = { id: "m" + i, x: i, y: [i], z: { w: i }, a1: 1, a2: 2, a3: 3, a4: 4, a5: 5, a6: 6 }; if (i % 2) Object.defineProperty(o, tag, { value: i, writable: true, configurable: true }); const { a1, ...r } = { ...o, extra: i }; many.push(r); }
out.push("many " + JSON.stringify(many.slice(0, 3)) + " " + many.reduce((s, r) => s + r.x + Object.keys(r).length + (r[tag] === undefined ? 0 : 1000), 0));
console.log(out.join("\n"));
