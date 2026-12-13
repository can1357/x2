// RUN: %tiers %s
// STDOUT-FILE: util_format_plain.out
// util.format of strings, numbers, booleans, null and undefined, whose plain case is native:
// every directive, an argument count above and below the directives, and the cases left to
// util.inspect (quoted strings, objects, symbols, BigInts).
const { format, inspect } = require("node:util");
const values = [0, -0, 7, -12.5, 1e21, 1e-7, NaN, Infinity, -Infinity, true, false, null, undefined, "", "s", "1.5e3"];
for (const v of values) {
  console.log(JSON.stringify([format(v), format("%s|%d|%i|%f|%j|%o|%O|%c|%%|%x", v, v, v, v, v, v, v, v), format(v, v), format("a", v)]));
}
console.log(JSON.stringify([format("%s %s", "one"), format("%%s %d"), format("%d %%", 1), format("%", 1), format("x%"), format("%s", "a", "b", 3)]));
console.log(JSON.stringify([format("%j %o %O", "q", "q", "q"), format("%s", { a: 1 }), format(Symbol("x"), 1), format("%d", 5n), format(1, [2])]));
console.log(JSON.stringify([format("\u20ac %s \ud83d\ude00 %d", "\u00e9", 4.5), format("%i", -0.5), format("%f", -0), format("%d", -0)]));
inspect.defaultOptions.numericSeparator = true;
console.log(format("%d %s", 1234567, 7654321.5));
inspect.defaultOptions.numericSeparator = false;
let total = 0;
for (let i = 0; i < 300; i++) total += format("row %d: %s %j", i, "x", i * 0.5).length;
console.log(total);
