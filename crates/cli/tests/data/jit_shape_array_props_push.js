// A token list with a named property (`links`) gets `push` and `at` from `Array.prototype` in
// the trace: no generic step for the method loads.
function lex(n) {
  const tokens = [];
  tokens.links = Object.create(null);
  let sum = 0;
  for (let i = 0; i < n; i++) {
    tokens.push({ raw: "x".repeat(i % 7) });
    sum += tokens.at(-1).raw.length + tokens.length;
  }
  return sum;
}
let total = 0;
for (let round = 0; round < 300; round++) total += lex(40);
console.log("array props push", total);
