// Arrays that carry a named property (a lexer's token list with its `links` table) still find
// `push`, `at` and the other methods on `Array.prototype`: the trace guards that the property
// table lacks the method's name instead of stepping the method load in the interpreter. An own
// `push` added later, a getter, or a replaced prototype on one of them is honoured.
function lex(n, shadow) {
  const tokens = [];
  tokens.links = Object.create(null);
  let sum = 0;
  for (let i = 0; i < n; i++) {
    tokens.push({ type: i % 3 === 0 ? "space" : "text", raw: "x".repeat(i % 7) });
    const last = tokens.at(-1);
    sum += last.raw.length + tokens.length;
    if (shadow === "own" && i === n - 3) tokens.push = function (t) { sum += 1000; return Array.prototype.push.call(this, t); };
    if (shadow === "getter" && i === n - 3) Object.defineProperty(tokens, "at", { get() { return () => ({ raw: "gg" }); } });
    if (shadow === "proto" && i === n - 3) Object.setPrototypeOf(tokens, { push() { sum += 7; return 0; }, at() { return { raw: "" }; }, get length() { return 0; } });
  }
  return sum + Object.keys(tokens.links).length;
}
let total = 0;
for (let round = 0; round < 300; round++) total += lex(40, round === 250 ? "own" : round === 260 ? "getter" : round === 270 ? "proto" : "");
console.log("array props methods", total);
