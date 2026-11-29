// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: json.out
const out = [];
const p = (label, v, ...rest) => out.push(label + " " + JSON.stringify(v, ...rest));
const sym = Symbol("s");
const a1 = [1, "two", { x: 3 }]; a1.extra = "named"; a1[sym] = "symval"; p("named+sym array", a1);
const a2 = [1, 2]; a2.toJSON = () => "own toJSON"; p("own toJSON array", a2);
const a3 = [1, 2]; Object.defineProperty(a3, "toJSON", { get() { return () => "getter toJSON"; } }); p("accessor toJSON array", a3);
const a4 = [1, 2]; Object.setPrototypeOf(a4, { toJSON() { return "proto toJSON"; } }); a4.x = 1; p("proto override array", a4);
const a5 = Object.freeze([1, { y: 2 }]); p("frozen array", a5);
const a6 = [1, 2, 3]; Object.defineProperty(a6, 1, { get() { return "elem getter"; }, enumerable: true }); p("accessor element", a6);
const a7 = [1, 2]; Object.defineProperty(a7, "meta", { value: 9, enumerable: false }); p("hidden named array", [a7, a7]);
const a8 = [3, 4]; Object.defineProperty(a8, 0, { value: 30, writable: false }); p("readonly element", a8);
const o1 = { a: 1, b: [1, 2], c: undefined, d: "x" }; Object.defineProperty(o1, sym, { value: { m: 1 }, writable: true, configurable: true }); p("memo-tagged object", o1);
const o2 = { a: 1 }; o2[sym] = 2; o2.z = 3; p("enumerable symbol object", o2);
const o3 = { a: 1, b: 2 }; Object.defineProperty(o3, "hidden", { value: 5, enumerable: false }); o3.c = 3; p("non-enumerable string key", o3);
const o4 = { a: 1 }; Object.defineProperty(o4, "g", { get() { return "got"; }, enumerable: true }); o4.b = 2; p("getter object", o4);
const o5 = Object.freeze({ cls: "openai", fam: "gpt", rev: { n: 5 } }); p("frozen object", o5);
const o6 = Object.setPrototypeOf({ a: 1 }, { toJSON() { return "proto toJSON obj"; } }); p("proto override object", o6);
const o7 = Object.setPrototypeOf({ a: 1 }, null); p("null proto object", o7);
const o8 = Object.preventExtensions({ a: 1, b: [2] }); p("non-extensible", o8);
const o9 = Object.seal({ 2: "two", 1: "one", k: "v" }); p("sealed with index keys", o9);
const o10 = { a: 1 }; Object.defineProperty(o10, sym, { get() { throw new Error("must not read"); } }); p("symbol accessor", o10);
const rows = Array.from({ length: 50 }, (_, i) => { const r = { id: "m" + i, n: i, input: ["text"], cost: { i: i / 3 } }; Object.defineProperty(r, sym, { value: i, writable: true, configurable: true }); return r; });
const arr = rows.slice(); Object.defineProperty(arr, Symbol("slice"), { value: true }); p("tagged rows", arr);
p("pretty tagged", [o1, a1, o5], null, 2);
p("replacer fn", o1, (k, v) => (k === "a" ? 10 : v));
p("allowlist", o3, ["a", "hidden", "c"]);
p("lone surrogates", { ["\ud800" + "k"]: "x\udc00y", ok: "é" });
// parse: wide documents with many distinct keys
const keys = Array.from({ length: 700 }, (_, i) => "key_" + i.toString(36) + "_" + "x".repeat(i % 7));
const doc = JSON.stringify(Array.from({ length: 30 }, (_, j) => Object.fromEntries(keys.slice(j * 20, j * 20 + 40 + (j % 30)).map((k, i) => [k, i % 3 ? k : i]))));
const back = JSON.parse(doc); out.push("parse roundtrip " + (JSON.stringify(back) === doc) + " " + back.length + " " + Object.keys(back[7]).length);
const nested = JSON.parse('{"a":{"b":1,"a":2,"b":3},"c":[{"k":1},{"k":2,"j":3}],"\\u0041":"\\ud83d\\ude00"}'); out.push("parse dup " + JSON.stringify(nested));
console.log(out.join("\n"));
