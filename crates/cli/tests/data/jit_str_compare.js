// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_str_compare.js.out

// String compares the tracing JIT records without temporaries: relational operators on two
// strings (UTF-16 code-unit order; one character against a constant), `a.toLowerCase() ===
// b.toLowerCase()` and its one-sided forms, `s.slice(a, b) === t`, `s.substring(a, b) === t`
// and their `.length`. Each section runs its cases REPS times in one hot loop: the first round
// is printed, later rounds count disagreements with it.
const REPS = 60;

function same(a, b) {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

const ORDER = ["", "a", "b", "ab", "abc", "abd", "B", "z", "\u00e9", "\u00e9t\u00e9", "\u00ff",
  "\u0100", "\u20ac", "\ue000", "\uffff", "\u{1f600}", "\u{1f600}a", "a\u{1f600}", "aa"];

function ordering() {
  let first = [];
  let bad = 0;
  for (let r = 0; r < REPS; r++) {
    const row = [];
    for (const a of ORDER) {
      for (const b of ORDER) {
        let bits = (a < b) * 1 + (a <= b) * 2 + (a > b) * 4 + (a >= b) * 8;
        if (a < b) bits += 16;
        if (a >= b) bits += 32;
        row.push(bits);
      }
    }
    if (r === 0) first = row;
    else if (!same(row, first)) bad++;
  }
  return [first, bad];
}

function oneChar() {
  const text = "Hello, W\u00f6rld! zz \u00e9\u00ff~ \u20ac ab";
  let first = [];
  let bad = 0;
  for (let r = 0; r < REPS; r++) {
    const row = [];
    for (let i = 0; i < text.length; i++) {
      const c = text[i];
      let bits = 0;
      if (c < "m") bits += 1;
      if (c <= "\u00e9") bits += 2;
      if ("a" > c) bits += 4;
      if (c >= " ") bits += 8;
      bits += (c < "z") * 16 + ("\u00ff" >= c) * 32 + (c < text[text.length - 1]) * 64;
      row.push(bits);
    }
    if (r === 0) first = row;
    else if (!same(row, first)) bad++;
  }
  return [first, bad];
}

const FOLD = [
  ["Hello", "hELLO"], ["Hello", "hELLo!"], ["", ""], ["a", ""], ["ABC", "abc"],
  ["\u00c9t\u00c9", "\u00e9t\u00e9"], ["stra\u00dfe", "STRASSE"], ["STRASSE", "stra\u00dfe"],
  ["\u00df", "ss"], ["\u00df", "SS"], ["\u00ff", "\u0178"], ["\u00ff", "\u00ff"], ["\u00b5", "\u039c"],
  ["\u00b5", "\u03bc"], ["\u00b5", "\u00b5"], ["\u0130", "i\u0307"], ["\u0130", "i"],
  ["\u0130", "\u0130"], ["\u{1f600}", "\u{1f600}"], ["Ab\u{1f600}", "aB\u{1f600}"],
  ["abc", "abcd"], ["\u00c0\u00d6\u00d8\u00de", "\u00e0\u00f6\u00f8\u00fe"], ["\u00d7", "\u00f7"],
  ["x", "X"], ["\u03a3", "\u03c3"],
];

function folding() {
  let first = [];
  let bad = 0;
  for (let r = 0; r < REPS; r++) {
    const row = [];
    for (const [x, y] of FOLD) {
      let bits = 0;
      if (x.toLowerCase() === y.toLowerCase()) bits += 1;
      if (x.toUpperCase() !== y.toUpperCase()) bits += 2;
      if (x.toLowerCase() == y.toLowerCase()) bits += 4;
      bits += (x.toLowerCase() === y) * 8 + (y === x.toLowerCase()) * 16 + (x.toUpperCase() == y) * 32;
      bits += (x.toLowerCase() === "hello") * 64 + ("STRASSE" !== x.toUpperCase()) * 128;
      bits += (x.toLowerCase() != y.toLowerCase()) * 256 + (y.toUpperCase() === x.toUpperCase()) * 512;
      const kept = x.toLowerCase();
      if (kept === y.toLowerCase()) bits += 2048;
      bits += kept.length * 4096;
      row.push(bits);
    }
    if (r === 0) first = row;
    else if (!same(row, first)) bad++;
  }
  return [first, bad];
}

function receivers() {
  const others = ["abc", "ABC", 7, "abd", { toLowerCase() { return "abc"; } }, "AbC", null, "abc"];
  let first = [];
  let bad = 0;
  for (let r = 0; r < REPS; r++) {
    const row = [];
    for (let i = 0; i < others.length; i++) {
      const x = "aBc";
      const y = others[i];
      let bits = 0;
      if (typeof y === "string" || (y !== null && typeof y === "object")) {
        bits += (x.toLowerCase() === y.toLowerCase()) * 1 + (y.toLowerCase() !== x.toLowerCase()) * 2;
      }
      bits += (x.toLowerCase() === y) * 4 + (x.toLowerCase() == y) * 8;
      row.push(bits);
    }
    if (r === 0) first = row;
    else if (!same(row, first)) bad++;
  }
  return [first, bad];
}

const BOUNDS = [undefined, -12, -11, -5, -1, 0, 1, 2, 5, 10, 11, 12];
const SLICED = ["hello world", "", "x", "\u00e9t\u00e9 caf\u00e9", "\u20acuro \u20ac", "a\u{1f600}b\u{1f600}c"];
const TARGETS = ["", "h", "hello", "world", "hello world", "hello world!", "lo w", "\u00e9t", "\u20ac",
  "\u{1f600}b", "uro \u20ac", "x"];

function slicing() {
  let first = [];
  let bad = 0;
  for (let r = 0; r < REPS; r++) {
    const row = [];
    for (const s of SLICED) {
      for (const a of BOUNDS) {
        for (const b of BOUNDS) {
          const n = s.slice(a, b).length * 10000 + s.substring(a, b).length * 100;
          let hit = 0;
          for (const t of TARGETS) {
            if (s.slice(a, b) === t) hit += 1;
            hit += (t !== s.substring(a, b)) * 2 + (s.slice(a, b) == t) * 4;
          }
          row.push(n + hit);
        }
      }
      row.push(s.slice(1, 3).length + (s.slice(1, 3) === "el") * 10 + (s.substring(5, 0) === "hello") * 100
        + (s.slice(-5) === "world") * 1000 + s.slice(0, -1).length * 10000 + s.substring(3).length * 100000);
    }
    if (r === 0) first = row;
    else if (!same(row, first)) bad++;
  }
  return [first, bad];
}

for (const [name, section] of [["ordering", ordering], ["one_char", oneChar], ["folding", folding],
  ["receivers", receivers], ["slicing", slicing]]) {
  const [values, bad] = section();
  console.log(name, bad, values.join(","));
}
