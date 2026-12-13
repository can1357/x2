// RUN: %tiers %s
// STDOUT-FILE: node_querystring.out
// node:querystring against Node's output: escape and unescape (surrogates, malformed
// sequences, unescapeBuffer), parse (separators of several units, maxKeys, `+`, repeated
// keys, custom decoders that throw) and stringify (arrays, numbers, bigints, custom
// encoders), and a replaced querystring.escape/unescape.
const qs = require("node:querystring");

const show = (label, f) => {
  try {
    console.log(label, JSON.stringify(f()));
  } catch (e) {
    console.log(label, "throws", e.name, e.code, e.message);
  }
};

for (const s of ["a b&c=d/é", "~!*()'", "\u{1F600}", "\uD800", "a\uDC00b", "\uD800x", 1, null, true, { toString() { return "o k"; } }]) {
  show(`escape ${JSON.stringify(String(s))}`, () => qs.escape(s));
}
for (const s of ["a%20b", "a+b", "%E2%82%AC", "%E2%82", "%zz", "%", "%4", "%C3%A9%", "%ED%A0%80", "abc"]) {
  show(`unescape ${JSON.stringify(s)}`, () => qs.unescape(s));
  show(`unescape-spaces ${JSON.stringify(s)}`, () => qs.unescape(s, true));
  show(`unescapeBuffer ${JSON.stringify(s)}`, () => qs.unescapeBuffer(s, true).toString("hex"));
}

const parses = [
  ["a=1&b=2&a=3"],
  ["a=1&&b=&=c&d"],
  ["a+b=c+d&e%20f=g%2Bh"],
  ["a=%E2%82%AC&b=%E2%82&c=%zz"],
  ["a:1;b:2", ";", ":"],
  ["a=>1<>b=>2", "<>", "=>"],
  ["a=1&b=2&c=3", null, null, { maxKeys: 2 }],
  ["a=1&b=2&c=3", null, null, { maxKeys: 0 }],
  ["a=1&b=2&c=3", null, null, { maxKeys: 1.5 }],
  ["a=%41&b=x+y", null, null, { decodeURIComponent: (s) => s.toUpperCase() }],
  ["a=%41&b=bad", null, null, { decodeURIComponent: (s) => { if (s === "bad") throw new Error("x"); return s; } }],
  ["__proto__=1&constructor=2&hasOwnProperty=3"],
  ["é=ü&\u{1F600}=\u{1F601}"],
  [""],
  [5],
  ["&&&"],
  ["a=b=c"],
];
for (const args of parses) {
  show(`parse ${JSON.stringify(args.slice(0, 3))}`, () => {
    const result = qs.parse(...args);
    return [Object.getPrototypeOf(result) === null, Object.entries(result)];
  });
}

const stringifies = [
  [{ a: 1, b: "x y", c: ["1", 2, true], d: [], e: null, f: undefined, g: NaN, h: 1e21, i: -0, j: 10n, k: {} }],
  [{ "a b": "c&d" }, ";", ":"],
  [{ a: "é", b: "\u{1F600}" }],
  [{ a: "x" }, null, null, { encodeURIComponent: (s) => `[${s}]` }],
  [{ a: 1, b: [2, 3] }, "&&", "=="],
  ["not an object"],
  [null],
  [[1, 2]],
];
for (const args of stringifies) {
  show(`stringify ${JSON.stringify(args.slice(1))}`, () => qs.stringify(...args));
}
show("stringify lone surrogate", () => qs.stringify({ a: "\uD800" }));

const escape = qs.escape;
qs.escape = (s) => `<${s}>`;
show("replaced escape", () => qs.stringify({ a: "b c" }));
qs.escape = escape;
const unescape = qs.unescape;
qs.unescape = (s) => `{${s}}`;
show("replaced unescape", () => qs.parse("a=%41&b"));
qs.unescape = unescape;
console.log(Object.keys(qs).join(","), qs.parse.length, qs.stringify.length, qs.escape.length, qs.unescape.length, qs.unescapeBuffer.length, qs.encode === qs.stringify, qs.decode === qs.parse);
