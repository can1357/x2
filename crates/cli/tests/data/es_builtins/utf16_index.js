// RUN: %tiers %s
// STDOUT-FILE: utf16_index.bun.out
// UTF-16 indexing of strings holding astral code points: `length`, `charCodeAt`,
// `codePointAt` and `s[i]` walked forwards and backwards on a 64Ki-unit string whose middle
// surrogates join into one code point, and also out of order on a string concatenation grows
// in place and on a literal (x2's random access is linear in the string's length).
const units = [];
for (let start = 0; start < 0x10000; start += 4096) {
  units.push(String.fromCharCode(...Array.from({ length: 4096 }, (_, offset) => start + offset)));
}
const all = units.join("");
let grown = "";
for (let i = 0; i < 1000; i++) grown += i % 37 === 0 ? "\u{1F600}x" : String.fromCharCode(97 + (i % 26));
const literal = "a\u{1F600}b\u{10FFFF}\u{E9}\u{10000}xy\u{1F601}z";

function walk(s, order) {
  let hash = 0;
  for (const i of order) {
    const unit = s.charCodeAt(i);
    const point = s.codePointAt(i);
    const char = s[i];
    hash = (hash * 31 + (Number.isNaN(unit) ? 7 : unit) + (point ?? 3) + (char === undefined ? 5 : char.charCodeAt(0))) | 0;
  }
  return hash;
}
const forward = (s) => Array.from({ length: s.length + 1 }, (_, i) => i);
const orders = (s) => [forward(s), forward(s).reverse()];
const jumps = (s) => forward(s).map((i) => (i * 7919) % (s.length + 1));

// Search and slice every UTF-16 boundary, including the middle of a pair.
for (const s of ["ab\u0300abc", "\u{1f600}ab\u{1f600}\u00e9ab\u{10000}", "x\ud800z\udc00\u{1f600}x"]) {
  const chars = Array.from({ length: s.length }, (_, i) => s.charCodeAt(i));
  const part = (i, j) => String.fromCharCode(...chars.slice(i, j));
  for (let pos = 0; pos <= chars.length; ++pos) {
    for (let end = pos; end <= chars.length; ++end) {
      if (s.slice(pos, end) !== part(pos, end)) throw new Error("UTF-16 slice mismatch");
    }
    for (const needle of ["a", "ab", "\u00e9", "\ud800", "\u{1f600}", "not found"]) {
      let first = -1, last = -1;
      for (let i = 0; i + needle.length <= s.length; ++i) {
        if (part(i, i + needle.length) !== needle) continue;
        if (i >= pos && first === -1) first = i;
        if (i <= pos) last = i;
      }
      if (s.indexOf(needle, pos) !== first || s.lastIndexOf(needle, pos) !== last ||
          s.startsWith(needle, pos) !== (part(pos, pos + needle.length) === needle) ||
          s.endsWith(needle, pos) !== (pos >= needle.length && part(pos - needle.length, pos) === needle)) {
        throw new Error("UTF-16 positioned search mismatch");
      }
    }
  }
}

let last;
// Hot loop: the compiled tiers run the string natives too.
for (let round = 0; round < 20; round++) {
  last = [
    [all.length, ...orders(all).map((order) => walk(all, order))],
    ...[grown, literal].map((s) => [s.length, ...orders(s).map((order) => walk(s, order)), walk(s, jumps(s))]),
  ].map((row) => row.join(","));
}
console.log(last.join("\n"));
console.log(
  [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 2, 0, 13, 5, 1]
    .map((i) => [literal.charCodeAt(i), literal.codePointAt(i), literal[i] === undefined ? "u" : literal[i].length].join(":"))
    .join(" "),
);
console.log(JSON.stringify([literal.slice(1, 3), literal.slice(2, 4), literal.substring(5, 9), literal.at(-1), literal.at(-2).charCodeAt(0)]));
