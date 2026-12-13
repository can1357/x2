// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// Indices that fall as a loop counter rises (`s[last - i]`): a loop trace checks the first
// index and, once before the loop, that the counter's limit keeps the last one nonnegative.
// Loops that run past index 0 read `NaN`/`undefined` there, as the interpreter does. The
// expressions between the checks recompute after an exit (pure runs), and `x / 5 | 0`
// truncates floats inline. Values are node's.

const table = new Uint8Array(256);
for (let i = 0; i < 256; i++) table[i] = (i * 37) & 63;

// A string read backwards from `last`, `stop - start` units; past index 0 `charCodeAt` is NaN.
function backwards(s, start, stop, last) {
  let total = 0;
  let nan = 0;
  for (let i = start; i < stop; i++) {
    const code = s.charCodeAt(last - i);
    if (code !== code) nan++;
    else total += table[code & 255] * 6 + 5;
  }
  return total * 1000 + nan;
}

// The same over a typed array, one unit short of the counter (`last - i - 1`).
function backwardsBytes(a, start, stop, last) {
  let total = 0;
  for (let i = start; i < stop; i++) total += a[last - i - 1] ?? -1;
  return total;
}

let text = "";
for (let i = 0; i < 300; i++) text += String.fromCharCode(48 + ((i * 7919) % 75));
const wide = "\u0100" + text.slice(1);
const bytes = new Uint8Array(300);
for (let i = 0; i < 300; i++) bytes[i] = (i * 31) & 255;

let digest = 0;
for (let round = 0; round < 40; round++) {
  const last = 299 - (round % 3);
  const start = round % 5;
  // The limit stays within `last + 1` for most rounds, then passes it by up to three.
  const stop = round < 30 ? last + 1 - (round % 7) : last + 1 + (round % 4);
  const s = round % 8 === 7 ? wide : text;
  digest = (digest * 31 + backwards(s, start, stop, last)) | 0;
  digest = (digest * 31 + backwardsBytes(bytes, start, stop, last)) | 0;
}
console.log(digest);

// The pure arithmetic before a read recomputes after an exit: a counter whose product
// leaves the int range, and an index argument whose `valueOf` runs once per call.
function products(a, k, n) {
  let total = 0;
  for (let i = 0; i < n; i++) total += a[(i * k) & 255] * (i * k);
  return total;
}
let calls = 0;
const index = { valueOf() { calls++; return 3; } };
function withObjects(s, n) {
  let total = 0;
  for (let i = 0; i < n; i++) total += s.charCodeAt(i % 4 === 0 ? index : i);
  return total;
}
console.log(products(bytes, 3, 200), products(bytes, 2 ** 40, 200), withObjects(text, 100), calls);

// `x | 0` and `x >>> 0` of floats: truncation, wrapping modulo 2**32, NaN and infinities.
function truncations(values) {
  let total = 0;
  let h = 0;
  for (let i = 0; i < values.length; i++) {
    const x = values[i] / 5;
    total += x | 0;
    h = (h * 33 + ((x * 3) >>> 0) + (~x | 0)) | 0;
  }
  return `${total} ${h}`;
}
const floats = [];
for (let i = 0; i < 200; i++) floats.push((i - 100) * 1.75, 2 ** 31 + i * 7.5, -(2 ** 33) - i, 1e300, -0.4);
floats.push(NaN, Infinity, -Infinity);
for (let r = 0; r < 3; r++) console.log(truncations(floats));

// Byte sums from just below the int range's top: adding a shifted byte overflows to a
// float at the boundary, where an exit undoes the add the trace already made.
function sums(a, from, n) {
  let total = from;
  for (let i = 0; i < n; i++) total += a[i];
  return total;
}
for (const from of [0, 2 ** 46 - 5000, -(2 ** 46) + 3, 2 ** 46 - 1]) console.log(sums(bytes, from, 300));

// A store ends a pure run: an overflow exit after it recomputes only what follows the store.
function storeThenOverflow(a, n, big) {
  let total = 0;
  for (let i = 0; i < n; i++) {
    a[i & 7] += 1;
    total += big * i;
  }
  return `${total} ${a.join()}`;
}
console.log(storeThenOverflow(new Int32Array(8), 100, 2 ** 40), storeThenOverflow([0, 0, 0, 0, 0, 0, 0, 0], 50, 3));

// STDOUT: -320651533
// STDOUT: 7641972 0 9000 25
// STDOUT: -257698011915 1904306915
// STDOUT: -257698011915 1904306915
// STDOUT: -257698011915 1904306915
// STDOUT: 38158
// STDOUT: 70368744210822
// STDOUT: -70368744139503
// STDOUT: 70368744215821
// STDOUT: 5442582557491200 13,13,13,13,12,12,12,12 3675 7,7,6,6,6,6,6,6
