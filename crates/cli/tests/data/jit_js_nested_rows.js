// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// STDOUT: empty rows 6300 700

// A nested loop whose inner loop sometimes runs no column (m = 0): the outer loop then
// passes the inner one without entering its trace, and with m = 1 it enters it each row.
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

// Rows whose inner loop runs no column (m = 0) take the outer loop past the inner one.
let none = 0, other = 0;
for (let k = 0; k < 40; k++) {
    const [t, c] = grid(35, k % 2 ? 0 : 1, 4);
    if (c === 0) none += t; else other += c;
}
console.log('empty rows ' + none + ' ' + other);
