// spectral-norm's inner loop alone, warm: the trace of `quotients` should compute
// `(i + j) * (i + j + 1)` unchecked in its loop body.
function a(i, j) {
    return ((i + j) * (i + j + 1) >>> 1) + i + 1;
}

function quotients(u, i, n) {
    let t = 0;
    for (let j = 0; j < n; j++) {
        t += u[j] / a(i, j);
    }
    return t;
}

const u = new Float64Array(2000).fill(1);
let s = 0;
for (let i = 0; i < 50; i++) {
    s += quotients(u, i, 2000);
}
console.log(s);
