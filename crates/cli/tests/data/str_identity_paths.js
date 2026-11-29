// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: str_identity_paths_js.out

// Template literals with one non-empty part and the strings of small integers, which x2
// may share; values only (string identity is not observable in JS). Output from node.

const empty = "";
const text = "text";
const high = "\uD83D";
const low = "\uDE00";
const shown = (value) => `${typeof value}:${JSON.stringify(value)}:${value.length}`;

console.log("== template literals");
console.log([
  `${text}`, `${empty}${text}`, `${text}${empty}`, `${empty}${text}${empty}${empty}`,
  `${empty}${empty}`, `${text}${text}`, `${text}!`, `${high}${empty}`, `${empty}${high}${low}`,
  `${high}${low}`, `${empty}${42}`, `${empty}${-0}`, `${empty}${null}`, `${empty}${[1, 2]}`,
].map(shown).join(" "));

function hotTemplates(pairs) {
  const out = [];
  for (const [left, right] of pairs) {
    out.push(`${left}${right}`);
    out.push(`<${left}>`);
  }
  return out;
}

const pairs = [];
for (let i = 0; i < 200; i++) {
  pairs.push([["", "a"], ["b", ""], ["", ""], ["c", "d"]][i % 4]);
}
pairs[120] = [high, low];
pairs[121] = ["", 7];
pairs[122] = [empty, { toString() { return "object"; } }];
const built = hotTemplates(pairs);
console.log(built.length, built.slice(0, 8).map(shown).join(" "), built.slice(240, 246).map(shown).join(" "));

console.log("== number strings");
const numbers = [-1025, -1024, -1, -0, 0, 1, 9, 10, 11, 99, 100, 255, 256, 999, 1000, 1023, 1024,
  1025, 2 ** 31, 2 ** 53, 1.5, 1e21, -1e-7, NaN, Infinity];
for (const n of numbers) {
  console.log(String(n), "" + n, n + "", `${n}`, n.toString(), n.toString(10), [n].join(), String(n).length);
}

function hotNumbers(count) {
  const out = [];
  for (let n = -20; n < count; n += 7) {
    out.push(String(n));
    out.push("" + n * 3);
    out.push(`${n}`);
  }
  return out;
}

const strings = hotNumbers(1200);
let total = 0;
let digits = 0;
for (const value of strings) {
  total += Number(value);
  digits += value.length;
}
console.log(strings.length, strings.slice(0, 6).join(","), strings.slice(-6).join(","), total, digits);
const keyed = {};
for (let n = 0; n < 1100; n += 97) {
  keyed[String(n)] = n;
}
console.log(Object.keys(keyed).join(","), keyed["500"], keyed[485], keyed["1067"]);
