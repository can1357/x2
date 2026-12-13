// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 16,26,28,2,8,50,60,42,32,90,92,82,72,66,124,106,112,122,124,130,136,146,156

// With 23 accumulators the counter is the first stack PHI on arm64.
// Narrowing leaves gaps between the PHIs; the back edge must still advance it.
function loop(count) {
  let a = 1, b = 2, c = 3, d = 4, e = 5, f = 6, g = 7, h = 8;
  let i = 9, j = 10, k = 11, l = 12, m = 13, n = 14, o = 15, p = 16;
  let q = 17, r = 18, s = 19, t = 20, u = 21, v = 22, w = 23;
  for (let index = 0; index < count; index++) {
    a ^= index ^ 1;
    b ^= index ^ 8;
    c ^= index ^ 15;
    d ^= index ^ 22;
    e ^= index ^ 29;
    f ^= index ^ 36;
    g ^= index ^ 43;
    h ^= index ^ 50;
    i ^= index ^ 57;
    j ^= index ^ 64;
    k ^= index ^ 71;
    l ^= index ^ 78;
    m ^= index ^ 85;
    n ^= index ^ 92;
    o ^= index ^ 99;
    p ^= index ^ 106;
    q ^= index ^ 113;
    r ^= index ^ 120;
    s ^= index ^ 127;
    t ^= index ^ 134;
    u ^= index ^ 141;
    v ^= index ^ 148;
    w ^= index ^ 155;
  }
  return [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p, q, r, s, t, u, v, w].join(',');
}
console.log(loop(17));
