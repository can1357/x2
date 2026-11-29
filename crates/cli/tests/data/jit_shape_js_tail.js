// RUN: %tiers %s
// STDOUT: tail 250237280 1531 0

// A squareAdd-like kernel inlined into a hot loop: its early returns and numeric tail merge
// into SELECTs, so no outcome leaves the loop trace through a side trace at the callee.
"use strict";

const f32 = Math.fround;

function squareAdd(x, add) {
    const p = x * x, sum = p + add, rounded = f32(sum);
    if (sum === rounded) return rounded;
    const residual = p >= add ? add - (sum - p) : p - (sum - add);
    if (residual === 0) return rounded;
    if (rounded === Infinity) {
        return sum === 2 ** 128 - 2 ** 103 && residual < 0 ? 2 ** 128 - 2 ** 104 : rounded;
    }
    if (rounded < sum ? residual <= 0 : residual >= 0) return rounded;
    const other = sum + (sum - rounded);
    return other === f32(other) ? other : rounded;
}

let total = 0, nonzero = 0, exact = 0;
for (let i = 0; i < 20000; i++) {
    const x = f32(i * 1.37 + 0.1), add = f32((i % 97) * 0.0317 + 1e-3);
    const r = squareAdd(x, add);
    const p = x * x, sum = p + add;
    if (sum === f32(sum)) exact++;
    else if (p >= add ? add - (sum - p) : p - (sum - add)) nonzero++;
    total = f32(total + r / 20000);
}
console.log('tail ' + total + ' ' + nonzero + ' ' + exact);
