// RUN: %tiers %s
// UNSET: FORCE_COLOR
// UNSET: NO_COLOR
// STDOUT-FILE: console_log_formats.out
// console.log of strings, numbers, booleans, null, undefined and format strings: the
// runtime's native line must print what Bun's formatter prints, in a loop the tiers compile.
const values = [0, -0, 7, -12, 2 ** 40, 1.5, -2.25, 1e21, 1e-7, 0.1 + 0.2, NaN, Infinity, -Infinity,
  true, false, null, undefined, "", "text", "a%b", "caf\u00e9", "\u20ac\ud83d\ude00"];
for (const v of values) {
  console.log(v);
  console.log(v, v);
  console.log("[%s] [%d] [%i] [%f] [%j] [%o] [%O] [%c] [%%] [%x]", v, v, v, v, v, v, v, v);
  console.log("%s", v, "%d", v);
}
console.log("%s %s", "only one");
console.log("%s");
console.log("100%", 5);
console.log("%", 5);
console.log("%%", "%s", 3);
console.log("%d %i", "12abc", "3.9");
console.log("%s|%j", { a: 1 }, "q\"s");
console.log(1, { a: 1 }, [2], "x");
console.log(new String("boxed"), 1);
console.log("\u20ac %s \ud83d\ude00 %d", "\u00e9", 4.5);
console.error("err", 1, "%d", 2);
console.info("%s:%d", "info", 3);
console.assert(false, "%s failed %d", "check", 9);
console.log();
for (let i = 0; i < 300; i++) console.log("row %d of %s:", i, "loop", i * 0.5, i % 2 === 0, null);
