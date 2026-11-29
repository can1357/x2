// RUN: %tiers %s
// STDOUT-FILE: string_noop.bun.out
// String methods whose result can equal the receiver (case mapping, trim, string-pattern
// replace, full-range slicing) and the URI encoders whose result can equal the argument, on
// both sides of each boundary: unchanged and changed text, ASCII / Latin-1 / BMP / astral
// storage, special mappings, lone surrogates and wrapper receivers.
const show = (value) => (typeof value === "string" ? JSON.stringify(value) + "#" + value.length : JSON.stringify(value));
const t = (name, f) => {
  try {
    console.log(name, show(f()));
  } catch (e) {
    console.log(name, "THROW", e.name);
  }
};

const cased = [
  "", "a", "A", "1", "abc", "ABC", "aBc", "already lower 123", "ALREADY UPPER 123", "!? -",
  "\u00e9", "\u00c9", "\u00e0\u00c0", "\u00df", "\u00ff", "\u00b5", "\u00d7\u00f7", "\u00aa\u00ba", "stra\u00dfe", "STRASSE",
  "\u03c9\u03bc\u03ad\u03b3\u03b1", "\u03a9\u039c\u0388\u0393\u0391", "\u043f\u0440\u0438\u0432\u0435\u0442", "\u041f\u0420\u0418\u0412\u0415\u0422",
  "\u65e5\u672c\u8a9e", "\u01c5", "\ufb00", "\ufb03", "\u0149", "\u0390", "\u0130", "\u0131", "\u212a", "\u2126", "\u0345",
  "\u0391\u03a3", "\u03a3", "\u0391\u03a3 \u0392", "\u0391\u03a3.", "\u0391\u03a3'\u0392", "\u0391'\u03a3", "\u0391\u03a3\u0391",
  "\u0391\u03a3\u0301", "\u03c3\u03c2", "\u038c\u03a3\u039f\u03a3 \u039f\u0394\u039f\u03a3", "\u03b1\u03c2",
  "\u{10400}", "\u{10428}", "\u{1f600}", "a\u{1f600}B", "\u{1f600}abc", "ABC\u{1f600}", "\u{10400}\u{1f600}",
  "\ud800", "A\ud800b", "\udc00Z", "\u03a3\ud800", "\u0391\u03a3\ud800", "\ud800\u0391\u03a3",
];
for (const s of cased) {
  t("case " + JSON.stringify(s), () => [s.toUpperCase(), s.toLowerCase(), s.toUpperCase() === s, s.toLowerCase() === s]);
}
for (const s of ["abc", "ABC", "\u00e9", "\u03a9", "\u{10400}"]) {
  t("case wrapper " + JSON.stringify(s), () => [
    String.prototype.toUpperCase.call(new String(s)),
    String.prototype.toLowerCase.call(new String(s)),
    typeof String.prototype.toUpperCase.call(new String(s)),
  ]);
}
t("case number", () => [String.prototype.toUpperCase.call(123), String.prototype.toLowerCase.call(1e21)]);
t("case boolean", () => [String.prototype.toUpperCase.call(true), String.prototype.toLowerCase.call(false)]);
t("case object", () => String.prototype.toLowerCase.call({ toString() { return "MiXeD"; } }));
t("case object lower", () => String.prototype.toLowerCase.call({ toString() { return "lower"; } }));
t("case null", () => String.prototype.toUpperCase.call(null));
t("case undefined", () => String.prototype.toLowerCase.call(undefined));

for (const s of ["abc", "ABC", "aBc", "\u00df", "\u0130", "I", "i", "\u0131", "\u03a3\u03a3", "\u{10400}", "\u65e5\u672c"]) {
  t("locale " + JSON.stringify(s), () => [
    s.toLocaleUpperCase(), s.toLocaleLowerCase(),
    s.toLocaleUpperCase("en-US"), s.toLocaleLowerCase("en-US"),
    s.toLocaleUpperCase("tr"), s.toLocaleLowerCase("tr"),
    s.toLocaleUpperCase(["az", "en"]), s.toLocaleLowerCase("lt"),
  ]);
}
t("locale tr unchanged", () => ["ABC".toLocaleUpperCase("tr") === "ABC", "\u0131i".toLocaleLowerCase("tr"), "I\u0300".toLocaleLowerCase("lt")]);
t("locale wrapper", () => [
  String.prototype.toLocaleUpperCase.call(new String("abc"), "tr"),
  String.prototype.toLocaleLowerCase.call(new String("ABC")),
  String.prototype.toLocaleUpperCase.call(42, "tr"),
]);
t("locale null", () => String.prototype.toLocaleUpperCase.call(null, "tr"));

const spaced = [
  "", "abc", " abc ", "\u00e9", " \u00e9\u00a0", "\u65e5\u672c", " \u65e5\u672c ", "\u3000\u65e5\u672c\u3000", "\ufeff\u65e5\u672c",
  "\u65e5\u672c\u2028", "\u2003\u2029", "\u{1f600}", " \u{1f600} ", "\u00a0\u{1f600}\u00a0", "\u{1f600}\t", "\ud800 ", " \udc00",
  "\u2000\ud800\u2000", "\u200b\u03a9\u200b", "\u03a9 \u03a9",
];
for (const s of spaced) {
  t("trim " + JSON.stringify(s), () => [s.trim(), s.trimStart(), s.trimEnd(), s.trim() === s]);
}
t("trim wrapper", () => [String.prototype.trim.call(new String(" \u03a9 ")), String.prototype.trimEnd.call(new String("\u03a9"))]);
t("trim number", () => String.prototype.trimStart.call(12));

let calls = 0;
const fn = (m, at) => { calls++; return "<" + m + "@" + at + ">"; };
const replaced = [
  ["\u65e5\u672c\u8a9e", "x", "y"], ["\u65e5\u672c\u8a9e", "\u672c", "X"], ["a\u00e9", "\u03a9", "y"], ["\u03a9", "\u03a9\u03a9", "y"],
  ["a\u{1f600}b", "\u{1f600}", "-"], ["a\u{1f600}b", "\ud83d", "-"], ["a\u{1f600}b", "\ude00", ""], ["a\u{1f600}b", "x", "-"],
  ["\u65e5\u672c", "", "-"], ["\u{1f600}", "", "-"], ["\u03a9$\u03a9", "$", "$$"], ["\u03a9ab\u03a9", "ab", "[$`|$&|$']"],
  ["\u03a9\u03a9\u03a9", "\u03a9", "o"], ["abc", "z", "\u03a9"], ["abc", "b", "\u03a9"], ["", "", "\u03a9"], ["", "x", "\u03a9"],
];
for (const [s, p, r] of replaced) {
  t("replace " + JSON.stringify([s, p, r]), () => [s.replace(p, r), s.replaceAll(p, r), s.replace(p, r) === s]);
}
for (const [s, p] of [["\u65e5\u672c", "x"], ["abc", "z"], ["\u{1f600}", "\ud800"], ["\u65e5\u672c\u65e5", "\u65e5"], ["ab", ""]]) {
  t("replace fn " + JSON.stringify([s, p]), () => {
    calls = 0;
    const one = s.replace(p, fn);
    const all = s.replaceAll(p, fn);
    return [one, all, calls];
  });
}
t("replace wrapper", () => [
  String.prototype.replace.call(new String("\u65e5\u672c"), "x", "y"),
  String.prototype.replaceAll.call(new String("\u65e5\u672c"), "\u672c", "y"),
  String.prototype.replace.call(1234, "9", "y"),
]);

const astral = ["a\u{1f600}b", "\u{1f600}", "\u{1f600}\u{1f600}", "\u{10400}x\u00e9\u03a9", "\ud800\u{1f600}\udc00", "ab\u03a9"];
for (const s of astral) {
  const n = s.length;
  t("slice " + JSON.stringify(s), () => [
    s.slice(), s.slice(0), s.slice(0, n), s.slice(-n), s.slice(-100, 100), s.slice(1), s.slice(0, -1), s.slice(1, 2), s.slice(n),
  ]);
  t("substring " + JSON.stringify(s), () => [s.substring(0), s.substring(0, n), s.substring(99, 0), s.substring(n, 0), s.substring(1, 3), s.substring(0, 0)]);
  t("substr " + JSON.stringify(s), () => [s.substr(0), s.substr(-100), s.substr(0, 100), s.substr(-n, n), s.substr(1, 1), s.substr(n)]);
}
t("slice wrapper", () => [String.prototype.slice.call(new String("a\u{1f600}"), 0), String.prototype.substring.call(new String("\u{1f600}"), 0, 2)]);

const uris = [
  "", "abc", "ABCxyz019-_.!~*'()", ";/?:@&=+$,#", "a b", "%", "\u00e9", "\u65e5\u672c", "\u{1f600}", "abc\u{1f600}",
  "\ud800\udc00", "a\ud800", "\udc00", "abc\ud800", "\ud800abc", "\u{1f600}\udc00", "http://x.y/a b?q=\u00e9#f",
];
for (const s of uris) {
  t("encodeURI " + JSON.stringify(s), () => encodeURI(s));
  t("encodeURIComponent " + JSON.stringify(s), () => encodeURIComponent(s));
}
t("encode non-string", () => [encodeURI(123), encodeURI(), encodeURIComponent(null), encodeURI(true), encodeURIComponent(1.5)]);
t("encode wrapper", () => [encodeURI(new String("abc")), encodeURIComponent(new String("a b")), typeof encodeURI(new String("abc"))]);
t("encode object", () => encodeURIComponent({ toString() { return "x/y"; } }));
t("decode", () => [decodeURI("abc"), decodeURI("%41%3B"), decodeURIComponent("%E6%97%A5"), decodeURIComponent("%3B")]);
t("decode bad", () => decodeURIComponent("%E6%97"));

const numbers = [
  -1, -0, 0, 9, 10, 1023, 1024, 1e21, 0.5, NaN, Infinity, -Infinity, 2048 / 2, 2046 / 2, 4 / 2, 1023.5 * 2, 0.1 * 3,
  1e-7, 2 ** 53, 123456789012345680000, -1023, 1023.0000000000001,
];
for (const n of numbers) {
  const label = Object.is(n, -0) ? "-0" : String(n);
  t("number " + label, () => [
    n.toString(), n.toString(10), String(n), [n].join(), `${n}`, "" + n, n + "", [n, n].join("-"), n.toPrecision(),
    Object.keys({ [n]: 1 })[0], Number.isSafeInteger(n) ? n.toString(16) + " " + n.toString(2) : "",
  ]);
}
t("number wrapper", () => [new Number(1023).toString(), Number.prototype.toString.call(new Number(2048 / 2)), String(new Number(-0))]);

let base = "ab";
for (let i = 0; i < 4; i++) base += "c";
let low = base.toLowerCase();
let up = base.toUpperCase();
let trimmed = base.trim();
low += "X";
base += "Y";
trimmed += "Z";
up += "W";
t("aliasing", () => [base, low, up, trimmed]);

const hot = ["abc", "ABC", "aBc", "\u00e9\u00c9", "\u03c3\u03a3", "\u{1f600}x", "\u65e5 ", " x ", "a\u00df"];
let digest = "";
let total = 0;
for (let i = 0; i < 300; i++) {
  const s = hot[i % hot.length];
  const u = s.toUpperCase();
  const l = s.toLowerCase();
  const sl = s.slice(0);
  total += u.length + l.length + sl.length + s.trim().length + encodeURIComponent(s).length + s.replace("q", "r").length;
  if (i % 37 === 0) digest += u + l + "|";
}
console.log("hot", total, JSON.stringify(digest));

let numTotal = 0;
let numDigest = "";
for (let i = 0; i < 1100; i++) {
  const half = i / 2;
  const s = i.toString();
  numTotal += s.length + half.toString().length + String(i * 1.0).length + [half].join().length + `${i / 1}`.length;
  if (i % 97 === 0 || i === 1023 || i === 1024) numDigest += s + ":" + half + ":" + (i * 2) / 2 + "|";
}
console.log("hot numbers", numTotal, numDigest);
