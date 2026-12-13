// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: -139
// STDOUT: 258

// Narrowing removes a PHI in the middle of the back-edge assignments.
// On x64 the earlier PHIs spill: a raw i64 here and shifted ints below.
function subtractXor() {
  let a = 7, b = 10, c = 13, d = 16, e = 19;
  let m = 23, n = 28, o = 33, p = 38, q = 43;
  for (let i = 0; i < 17; i++) {
    a = (m - a) | 0; m = a ^ m;
    b = (n - b) | 0; n = b ^ n;
    c = (o - c) | 0; o = c ^ o;
    d = (p - d) | 0; p = d ^ p;
    e = q ^ e; q = e ^ q;
  }
  return a + m + b + n + c + o + d + p + e + q;
}

function xorPairs() {
  let a = 7, b = 10, c = 13, d = 16;
  let m = 23, n = 28, o = 33, p = 38;
  for (let i = 0; i < 17; i++) {
    a = m ^ a; m = a ^ m;
    b = n ^ b; n = b ^ n;
    c = o ^ c; o = c ^ o;
    d = p ^ d; p = d ^ p;
  }
  return a + m + b + n + c + o + d + p;
}

console.log(subtractXor());
console.log(xorPairs());
