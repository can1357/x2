// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// STDOUT: rows 906.75 28000 700
// STDOUT: rebound 7600 15200

// A row-by-column DP: the inner loop runs every row, so the inner loop's trace takes the
// rows and its exit's side trace runs the row setup back to the inner loop's anchor; the
// outer header gets no trace of its own. The callees are top-level functions, pinned by
// identity: rebinding one exits and runs the new function.
"use strict";

function cost(a, b) {
    return a > b ? (a - b) * 0.5 : (b - a) * 0.25;
}

let step = function (x) { return x + 1; };

function grid(n, m, width) {
    const row = new Float64Array(width), seen = new Int32Array(width);
    let total = 0, count = 0;
    for (let i = 1; i <= n; i++) {
        let left = i * 0.5;
        row[0] = left;
        for (let j = 1; j <= m; j++) {
            const up = row[j] + cost(i, j);
            const across = left + cost(j, i);
            left = up <= across ? up : across;
            row[j] = left;
            seen[j] = step(seen[j]);
            count++;
        }
        total += row[m];
    }
    let rows = 0;
    for (let j = 0; j < width; j++) rows += seen[j];
    return [total, count, rows];
}

let sum = 0, cells = 0, rows = 0;
for (let k = 0; k < 40; k++) {
    const [t, c, r] = grid(25, 28, 32);
    sum += t; cells += c; rows = r;
}
console.log('rows ' + sum / 40 + ' ' + cells + ' ' + rows);

let before = 0, after = 0;
for (let k = 0; k < 20; k++) before += grid(19, 20, 24)[2];
step = function (x) { return x + 2; };
for (let k = 0; k < 20; k++) after += grid(19, 20, 24)[2];
console.log('rebound ' + before + ' ' + after);
