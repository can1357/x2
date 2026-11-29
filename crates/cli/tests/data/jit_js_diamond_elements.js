// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 --deopt-stress %s
// STDOUT: walk 591295
// STDOUT: shift 444757 700729
// STDOUT: order 7243 63 64 -0

// Diamonds whose arms load typed-array elements and store into the same elements: both
// outcomes, the last steps where the arm not taken would read before the start of its
// array, loads after a store in the same arm (another buffer, then one shared with the
// stored view), and arms that store the same elements in a different order.
"use strict";

// faces' walk: each step emits a triangle from the a-side or the b-side.
function walk(a, b, ups, out) {
    let i = a.length, j = b.length, ai = a[0], bj = b[0], h = 0;
    for (let k = 0; k < out.length; k += 3) {
        const up = ups[k / 3] !== 0;
        if (up) {
            out[k] = a[--i]; out[k + 1] = ai; out[k + 2] = bj;
            ai = a[i];
        } else {
            out[k] = ai; out[k + 1] = bj; out[k + 2] = b[--j];
            bj = b[j];
        }
        h = (h * 31 + out[k] * 7 + out[k + 1] * 3 + out[k + 2]) % 1000003;
    }
    return h;
}
{
    const n = 30, m = 22, a = new Int32Array(n), b = new Int32Array(m);
    for (let i = 0; i < n; i++) a[i] = i * 3 + 1;
    for (let j = 0; j < m; j++) b[j] = -j * 5 - 2;
    let total = 0;
    for (let round = 0; round < 30; round++) {
        // Exactly n up-steps and m others: the last steps take one side to its first element
        // while the other side's index is already at 0.
        const ups = new Uint8Array(n + m);
        let left = n, s = round;
        for (let t = 0; t < n + m; t++) {
            s = (s * 1103515245 + 12345) % 2147483648;
            const up = left > 0 && (t - (n - left) >= m || (s >> 8) % 2 === 0);
            ups[t] = up ? 1 : 0;
            if (up) left--;
        }
        total = (total * 17 + walk(a, b, ups, new Int32Array(3 * (n + m)))) % 1000003;
    }
    console.log('walk ' + total);
}

// A load after a store in the same arm: from another buffer, then from a view sharing the
// stored view's buffer (the store must be visible).
function shift(out, src, flags) {
    let s = 0;
    for (let k = 0; k < flags.length; k++) {
        let v;
        if (flags[k]) { out[k] = k * 2 + 1; v = src[k]; } else { v = -1; }
        s = s * 3 + v;
        s %= 1000003;
    }
    return s;
}
{
    const flags = new Uint8Array(48);
    for (let k = 0; k < 48; k++) flags[k] = (k * 7) % 3 === 0 ? 0 : 1;
    const outA = new Int32Array(48), other = new Int32Array(48).fill(5);
    let r1 = 0;
    for (let t = 0; t < 20; t++) r1 = (r1 + shift(outA, other, flags)) % 1000003;
    const outB = new Int32Array(48), alias = new Int32Array(outB.buffer);
    let r2 = 0;
    for (let t = 0; t < 20; t++) { outB.fill(0); r2 = (r2 + shift(outB, alias, flags)) % 1000003; }
    console.log('shift ' + r1 + ' ' + r2);
}

// Both arms store the same two elements, in different orders; float elements with -0 and NaN.
function order(o, f, xs) {
    let z = 0;
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i];
        if (x >= 0) { o[0] = i; o[1] = i + 1; f[0] = x; }
        else { o[1] = i * 2; o[0] = i - 1; f[0] = -x; }
        z += o[0] * 2 + o[1] + (f[0] === f[0] ? f[0] : 100);
    }
    return z;
}
{
    const xs = [];
    for (let i = 0; i < 60; i++) xs.push(i % 5 === 0 ? -0 : (i % 3 === 0 ? -i * 0.5 : i * 0.25));
    xs.push(NaN, -1.5, 2.5, -0);
    const o = new Int32Array(2), f = new Float32Array(1);
    console.log('order ' + order(o, f, xs) + ' ' + o[0] + ' ' + o[1] + ' ' + (Object.is(f[0], -0) ? '-0' : f[0]));
}
