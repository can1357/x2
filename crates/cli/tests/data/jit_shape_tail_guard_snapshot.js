// A ternary returned after a sticky `test`, whose `lastIndex` store the trace makes, and a call
// before it that stores (a dict key added or set): the branch is if-converted with one successor
// left behind a guard, and that guard exits to the state after the store, not before the `test`.
const OPENER = / {0,3}(\$\$)[ \t]*\n/y;
const bag = {};
function opener(src, from) {
  OPENER.lastIndex = from;
  return OPENER.test(src) ? OPENER.lastIndex - from : 0;
}
function run(n) {
  const src = "see http://a.b and www.c.d; $$\nx\n$$\n ".repeat(4);
  let s = 0;
  for (let i = 0; i < n; i++) {
    bag["k" + (i & 3)] = i;
    s += opener(src, i % src.length);
  }
  return s;
}
let out = 0;
for (let k = 0; k < 6; k++) out = run(3000);
console.log("tail snapshot", out);
