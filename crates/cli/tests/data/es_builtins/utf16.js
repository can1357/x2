// RUN: %tiers %s
// STDOUT-FILE: utf16.bun.out
// UTF-16 string semantics: lone surrogates joined by any concatenation form one code point.
const H = "\ud83d", L = "\ude0a", E = "😊";
const checks = () => [
  H + L === E,
  `${H}${L}` === E,
  `x${H}${L}y` === "x" + E + "y",
  [H, L].join("") === E,
  [H, 1].join(L) === E + "1",
  H.concat(L) === E,
  (L + H).repeat(2) === L + E + H,
  H.padEnd(2, L) === E,
  L.padStart(2, H) === E,
  (H + "x" + L).replace("x", "") === E,
  E.slice(0, 1) + E.slice(1) === E,
  E.split("").join("") === E,
  [H].toString() + [L].toString() === E,
  ({ [H + L]: 1 })[E] === 1,
  (H + L).length === 2,
  (H + L).codePointAt(0) === 0x1f60a,
  String(H) + String(L) === E,
  "a\ud83d".slice(1) + "\ude0ab".slice(0, 1) === E,
  (H + L) == E,
  (E + E).indexOf(L + H, 1) === 1,
  (E + E).lastIndexOf(L, 2) === 1,
  (E + E).lastIndexOf(L + H, 0) === -1,
  ("a" + E + "b").includes(H, 1),
  (E + "b").startsWith(L + "b", 1),
  ("a" + E).endsWith("a" + H, 2),
  ("abcΩ").startsWith("bc", 1),
];
let last;
// Hot loop: the tracing JIT records the concatenations.
for (let i = 0; i < 300; i++) {
  let s = "";
  for (const c of [H, L]) s += c;
  last = s === E && checks().every((x) => x);
}
console.log("utf16", last);
console.log(checks().map((x, i) => (x ? "" : "fail " + i)).join(""));
console.log("\ud800a\udc00".isWellFormed(), E.isWellFormed(), [..."\ud800a\udc00".toWellFormed()].map((c) => c.charCodeAt(0)).join());
