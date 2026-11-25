// Reuse one hot loop with bounds, bias and view size that invalidate different
// pre-header predicates. Observe the actual product as well as its ToUint32 bits.
function series(from, to, bias, view) {
    let bits = 0, zeros = 0, sum = 0, reads = 0;
    for (let i = from; i < to; ++i) {
        const a = bias + i;
        const product = a * (i - bias);
        bits ^= product >>> 1;
        if (Object.is(product, -0)) ++zeros;
        sum += product;
        if (view[i] === 0) ++reads;
    }
    return [bits, zeros, String(sum), reads];
}
const view = new Float64Array(64);
for (let i = 0; i < 20; ++i) series(0, 64, 5, view);
for (const bias of [5, -5, 46341, 2 ** 23, 2 ** 27 + 1, 2 ** 32 + 1,
                    2 ** 46, 2 ** 53, -0, 0.5, NaN, Infinity, -Infinity]) {
    console.log(JSON.stringify(series(-8, 66, bias, view)));
}
// Checked pre-roll products still fit, but a later product must leave the immediate range.
console.log(JSON.stringify(series(2 ** 23 - 16, 2 ** 23 + 16, 1, view)));
