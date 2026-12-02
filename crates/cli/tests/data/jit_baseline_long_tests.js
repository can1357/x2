// One function whose baseline body outgrows `tbz`'s ±32 KiB: its type and mode tests
// branch to slow paths in the cold section, beyond the hot one.
let body = "let t = 0;\n";
for (let i = 0; i < 64; i++) {
  body += `t += a[${i % 7}] + o.v${i % 4}; o.w = t & 7; a[${i % 7}] = a[${(i + 1) % 7}] | 0; if (s.length > ${i}) t++;\n`;
}
const big = new Function("a", "o", "s", body + "return t;");

const o = { v0: 1, v1: 2, v2: 3, v3: 4, w: 0 };
const ints = [1, 2, 3, 4, 5, 6, 7];
let r = 0;
for (let k = 0; k < 700; k++) r = (r + big(ints, o, "abcdefghij")) | 0;
// The compiled body's slow paths: doubles, a holey array, a string, a getter.
const holes = [1.5, , 3, 4, 5, 6, 7];
const getter = { get v0() { return 0.25; }, v1: "x", v2: 3, v3: 4, w: 0 };
const out = [r, ints.join(","), o.w];
for (let k = 0; k < 3; k++) {
  out.push(big([0.5, 2, 3, 4, 5, 6, 7], o, "abc"));
  out.push(big(holes.slice(), o, ""));
  out.push(String(big(ints.slice(), getter, "abcdefghijklmnopqrstuvwxyz".repeat(3))).length);
}
console.log(out.join(" "));
