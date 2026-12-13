// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: dp 3392
// STDOUT: orders -75
// STDOUT: wrap 863823 -879442
// STDOUT: floats 320 160 360
// STDOUT: js select minmax ok

// Conditional integer min/max selects (`a < b ? a : b`, `<=`, `>`, `>=`, one-armed `if`),
// single-row DP over a module-level typed array with BMP/2-byte/astral `charCodeAt`,
// and float select edge cases (NaN and signed zeros must not fold to MIN/MAX).

let row = new Uint32Array(16);

function levSingleRow(a, b) {
    if (a.length > b.length) [a, b] = [b, a];
    const m = a.length, n = b.length;
    if (row.length <= m) row = new Uint32Array(2 * m + 2);
    for (let i = 0; i <= m; i++) row[i] = i;
    for (let j = 1; j <= n; j++) {
        const cb = b.charCodeAt(j - 1);
        let diag = j - 1;
        let left = j;
        row[0] = j;
        for (let i = 1; i <= m; i++) {
            const up = row[i];
            let v = a.charCodeAt(i - 1) === cb ? diag : diag + 1;
            const k = (up < left ? up : left) + 1;
            if (k < v) v = k;
            row[i] = v;
            diag = up;
            left = v;
        }
    }
    return row[m];
}

const words = [
    "kitten", "sitting", "", "a", "flaw", "lawn",
    "kitten".repeat(12), "sitting".repeat(11),
    "k€tten", "kïtten", "a😀b", "a💩b",
];
let levSum = 0;
for (const x of words) for (const y of words) levSum += levSingleRow(x, y);
console.log("dp", levSum);

// All four integer relational forms and both operand orders, including ties and negatives.
function allOrders(n) {
    let s = 0;
    for (let i = -n; i <= n; i++) {
        const a = (i * 37) % 97;
        const b = (i * 53 - 11) % 97;
        const mn1 = a < b ? a : b;
        const mn2 = a <= b ? a : b;
        const mn3 = a > b ? b : a;
        const mn4 = a >= b ? b : a;
        const mx1 = a < b ? b : a;
        const mx2 = a <= b ? b : a;
        const mx3 = a > b ? a : b;
        const mx4 = a >= b ? a : b;
        let clamped = a;
        if (b < clamped) clamped = b;
        let upper = a;
        if (b > upper) upper = b;
        s += mn1 + mn2 + mn3 + mn4 + mx1 + mx2 + mx3 + mx4 + clamped + upper;
    }
    return s;
}
console.log("orders", allOrders(300));

// Wrapping Uint32Array near 2^32 - 1 and Int32Array near -2^31.
function wrappingRow(n) {
    const u = new Uint32Array(n);
    const s = new Int32Array(n);
    for (let i = 0; i < n; i++) {
        u[i] = (0xfffffffd + (i % 5)) >>> 0;
        s[i] = -0x7ffffffd + (i % 7);
    }
    let leftU = u[0], diagU = u[0];
    let leftS = s[0], diagS = s[0];
    for (let i = 1; i < n; i++) {
        const upU = u[i];
        let vU = (i & 1) === 0 ? diagU : diagU + 1;
        const kU = (upU < leftU ? upU : leftU) + 1;
        if (kU < vU) vU = kU;
        u[i] = vU;
        diagU = upU;
        leftU = vU;

        const upS = s[i];
        let vS = (i & 1) === 0 ? diagS : diagS - 1;
        const kS = (upS > leftS ? upS : leftS) - 1;
        if (kS > vS) vS = kS;
        s[i] = vS;
        diagS = upS;
        leftS = vS;
    }
    let su = 0, ss = 0;
    for (let i = 0; i < n; i++) {
        su = (su + u[i]) % 1000003;
        ss = (ss + s[i]) % 1000003;
    }
    return [su, ss];
}
console.log("wrap", ...wrappingRow(400));

// Float selects must preserve IEEE NaN and signed-zero arm selection.
function floatSelects(n) {
    const xs = [-0.0, 0.0, NaN, -1.5, 2.5, 0.0, -0.0];
    const ys = [0.0, -0.0, 1.0, NaN, 2.5, -0.0, 0.0];
    let negZeros = 0, nans = 0, sum = 0;
    for (let i = 0; i < n; i++) {
        const a = xs[i % xs.length];
        const b = ys[i % ys.length];
        const r1 = a < b ? a : b;
        const r2 = a <= b ? a : b;
        const r3 = a < b ? b : a;
        const r4 = a <= b ? b : a;
        for (const r of [r1, r2, r3, r4]) {
            if (Object.is(r, -0.0)) negZeros++;
            else if (Number.isNaN(r)) nans++;
            else sum += r;
        }
    }
    return [negZeros, nans, sum];
}
console.log("floats", ...floatSelects(280));
console.log("js select minmax ok");
