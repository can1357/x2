// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: numeric values ok

function compare(values, limits) {
    const rows = [null, null, null, null];
    for (let i = 0; i < 64; ++i) {
        const k = i & 3, a = values[k], b = limits[k];
        rows[k] = [a === b, a != b, 0 <= a, a > 0, a == 0, 0 !== a, a < b, b >= a];
    }
    return rows;
}
function check(rows, masks) {
    for (let k = 0; k < 4; ++k) {
        for (let bit = 0; bit < 8; ++bit) {
            if (rows[k][bit] !== ((masks[k] & (1 << bit)) !== 0)) throw new Error(k + ':' + bit);
        }
    }
}
check(compare(new Float64Array([NaN, -0, 1.5, -Infinity]), [0, 0, 1, -1]), [34, 149, 46, 226]);
let calls = 0;
const zero = {valueOf() { ++calls; return 0; }};
check(compare([0n, '0', false, zero], [0, 0, 0, 0]), [180, 180, 180, 180]);
if (calls !== 96) throw new Error('coercions: ' + calls);
console.log('numeric values ok');
