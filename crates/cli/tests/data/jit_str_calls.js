// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_str_calls.js.out

// Fused string calls (`charAt`/`at` leaves, `s.split(a).join(b)`) against node and bun: each
// case runs in a hot loop, and the inputs change mid-loop so the fused groups exit.

function show(value) {
  if (value === undefined) return "undefined";
  return JSON.stringify(value);
}

function charAts(text, indices, rounds) {
  const out = [];
  for (const index of indices) {
    let last;
    let hits = 0;
    for (let i = 0; i < rounds; i++) {
      last = text.charAt(index);
      if (text.charAt(index) === "b") hits++;
    }
    out.push(show(last) + ":" + hits);
  }
  return out.join(" ");
}

function ats(text, indices, rounds) {
  const out = [];
  for (const index of indices) {
    let last;
    for (let i = 0; i < rounds; i++) last = text.at(index);
    out.push(show(last));
  }
  return out.join(" ");
}

function noArgument(text, rounds) {
  let a, b;
  for (let i = 0; i < rounds; i++) {
    a = text.charAt();
    b = text.at();
  }
  return show(a) + " " + show(b);
}

const INDICES = [0, 1, 2, 3, 4, 7, -1, -2, -4, -5, 1.5, -0.5, 2.9, NaN, Infinity, -Infinity, "1", true, null];
for (const text of ["abcd", "\xe9b\xff\x00", "\u4e2db\u6587\u0100", "a\u{1F600}b", "", "b"]) {
  console.log(charAts(text, INDICES, 200));
  console.log(ats(text, INDICES, 200));
  console.log(noArgument(text, 200));
}

// The index walks in and out of range in one loop; the receiver changes width.
function walk(rounds) {
  const texts = ["hello", "h\xe9llo", "\u4e2d\u6587\u5b57", "x\u{1F600}y"];
  let codes = 0;
  let misses = 0;
  let undefs = 0;
  let found = 0;
  for (let i = 0; i < rounds; i++) {
    const text = texts[(i >> 6) % texts.length];
    const index = (i % 13) - 4;
    const c = text.charAt(index);
    if (c === "") misses++;
    else codes += c.charCodeAt(0);
    const a = text.at(index);
    if (a === undefined) undefs++;
    else codes += a.length;
    if (text.charAt(i % 7) === "l") found++;
  }
  return [codes, misses, undefs, found].join(",");
}
console.log(walk(2000));

function splitJoin(cases, rounds) {
  const out = [];
  for (const [text, a, b] of cases) {
    let last;
    let total = 0;
    for (let i = 0; i < rounds; i++) {
      last = b === undefined ? text.split(a).join() : text.split(a).join(b);
      total += last.length;
    }
    out.push(show(last) + ":" + total);
  }
  return out.join("\n");
}

const CASES = [
  ["abc", "x", "-"],
  ["a,b,,c", ",", ";"],
  ["aaaa", "aa", "b"],
  ["aaa", "aa", "<>"],
  [",a,b,", ",", "+"],
  ["one two", " ", "$&"],
  ["one two", " ", "$1$'$`$$"],
  ["a b c", " ", undefined],
  ["caf\xe9 au lait", "\xe9", "e"],
  ["\u0100\u0101\u0100", "\u0101", "\u4e2d"],
  ["a\u{1F600}b\u{1F600}c", "\u{1F600}", "--"],
  ["a\u{1F600}b", "\uD83D", "|"],
  ["a\u{1F600}b", "\uDE00", "|"],
  ["ab", "", "-"],
  ["a\u{1F600}", "", ","],
  ["", "a", "b"],
  ["abc", "abc", ""],
  ["x.y", ".", "\uDE00\uD83D"],
];
console.log(splitJoin(CASES, 300));

// Literal joins with a constant and a local separator, the inputs changing every 50 rounds.
function mixed(rounds) {
  const items = [["a.b.c", "."], ["p q", " "], ["\u4e2d.\u6587", "."], ["a\u{1F600}b", "\uD83D"], ["x", ""]];
  const dash = "-";
  let total = 0;
  const seen = [];
  for (let i = 0; i < rounds; i++) {
    const [text, a] = items[(i / 50 | 0) % items.length];
    const r = text.split(a).join(dash) + text.split(a).join("$&") + text.split(a).join();
    total += r.length;
    if (i % 50 === 0) seen.push(r);
  }
  return total + " " + JSON.stringify(seen);
}
console.log(mixed(1000));

// Array.prototype.join replaced in the middle of a hot loop, then restored.
function patched(rounds) {
  const original = Array.prototype.join;
  let out = "";
  for (let i = 0; i < rounds; i++) {
    if (i === 200) Array.prototype.join = function (sep) { return "patched(" + this.length + sep + ")"; };
    if (i === 260) Array.prototype.join = original;
    const r = "a-b".split("-").join("+");
    if (i % 20 === 0) out += r + " ";
  }
  return out;
}
console.log(patched(400));
