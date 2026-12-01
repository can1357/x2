// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit-stress %s
// STDOUT-FILE: whitespace_gaps.out
// Documents with whitespace gaps of every kind and length around tokens (including gaps
// longer than 64 and 128 bytes and gaps crossing those boundaries), parsed in a loop, with
// their errors; JSON Lines chunks of the same; then stringified back.
const gaps = ["", " ", "\n", "\t\r\n ", " ".repeat(63), "\n" + " ".repeat(64), " \t".repeat(70), "\r".repeat(200)];
function document(i) {
  const gap = gaps[i % gaps.length];
  const other = gaps[(i * 3 + 1) % gaps.length];
  const items = ["1.5", "-0", "true", "false", "null", '"s"', "[]"].map((x) => gap + x + other);
  return gap + "[" + items.join(",") + "," + other + '{"k"' + gap + ":" + other + "[1,2]}]" + other;
}
let total = 0;
for (let i = 0; i < 400; i++) total += JSON.stringify(JSON.parse(document(i))).length;
console.log(total, JSON.stringify(JSON.parse(document(5))), JSON.stringify(JSON.parse(document(7))));
const bad = [" ".repeat(300) + "nul", "", "  ", " ".repeat(130), "\n".repeat(70) + "tru"];
for (const text of bad) {
  const seen = new Set();
  let last;
  for (let i = 0; i < 60; i++) {
    try { last = JSON.stringify(JSON.parse(text)); } catch (error) { last = `${error.name}: ${error.message}`; }
    seen.add(last);
  }
  console.log(JSON.stringify(text.slice(0, 12)), seen.size, last);
}
const long = " ".repeat(5000) + "[" + Array(400).fill("1.25").join(" , ") + "]" + "\n".repeat(999);
console.log(JSON.parse(long).slice(-3).join(","), JSON.parse(long).length);
