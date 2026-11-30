// RUN: %tiers %s
// STDOUT: ok
// String repeat, padStart/padEnd and hole joins: every fill and text width, short and bulk runs.
function check(got, want, what) {
  if (got !== want) throw new Error(`${what}: ${got.length} vs ${want.length}`);
}
for (const n of [3, 17, 1000, 70000]) {
  for (const fill of ["-", "é", "ā", "ab", "āb", "😀", "\ud800", "x\udc00"]) {
    const run = fill.repeat(n).slice(0, n);
    for (const text of ["x", "é", "ā", "😀", "\udc00", "\ud800"]) {
      check(text.padStart(text.length + n, fill), run + text, `padStart ${n} ${fill} ${text}`);
      check(text.padEnd(text.length + n, fill), text + run, `padEnd ${n} ${fill} ${text}`);
    }
  }
  check("x".padStart(n + 1), " ".repeat(n) + "x", `padStart ${n}`);
  for (const unit of ["a", "ab", "é", "ā", "😀", "ā😀", "\udc00x\ud800"]) {
    check(unit.repeat(n), Array.from({ length: n }, () => unit).join(""), `repeat ${n} ${unit}`);
    check(Array(n + 1).join(unit), unit.repeat(n), `hole join ${n} ${unit}`);
  }
  check(new Array(n).fill(null).join("-"), "-".repeat(n - 1), `null join ${n}`);
}
check([undefined, null, , "a"].join("-"), "---a", "mixed join");
Array.prototype[1] = "P";
check(Array(3).join("-"), "-P-", "inherited element");
delete Array.prototype[1];
Object.prototype[0] = "O";
check(Array(3).join("-"), "O--", "inherited from Object.prototype");
delete Object.prototype[0];
check(Array(3).join("-"), "--", "clean chain again");
const sparse = Array(3);
Object.defineProperty(sparse, 2, { get() { return "G"; } });
check(sparse.join("-"), "--G", "own getter");
console.log("ok");
