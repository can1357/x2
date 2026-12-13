// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: 1529400710

// Pad the caller so its resume PC looks like a live IR ref. The final typed-array
// load exits inside inner; narrowing must not rewrite the caller's return address.
function inner(a, b, arr, idx) {
  let t = (a + 1) | 0;
  let r = (t ^ (b << 1)) | 0;
  let v = arr[idx];
  if (v === undefined) return r + 7;
  return (r ^ v) | 0;
}
const arr = new Int32Array(30);
for (let i = 0; i < 30; i++) arr[i] = i + 1;
const body =
  "let x = 0;\n" +
  "x = x + 1;\n".repeat(16403) +
  "let a = 1234567, b = 7654321, acc = 0;\n" +
  "for (let i = 0; i < 31; i++) { let r = inner(a, b, arr, i); a = (a ^ r) | 0; b = (b + r) | 0; acc = (acc ^ a) | 0; }\n" +
  "return acc ^ x;\n";
console.log(new Function("inner", "arr", body)(inner, arr));
