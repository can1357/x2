// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: [[5333333340000,0],[20000,20000],10000,[0,20000]]

// The sign of a zero product: a square is never -0, `x * 0` is for a negative x, and so is
// `x * y` when one factor is zero and the other negative.

function squares(n) {
    let s = 0, negative = 0;
    for (let i = -n; i < n; i++) {
        const p = i * i;
        s += p;
        if (Object.is(p, -0)) negative++;
    }
    return [s, negative];
}

function byZero(n) {
    let negative = 0, positive = 0;
    for (let i = -n; i < n; i++) {
        const p = i * 0;
        if (Object.is(p, -0)) negative++;
        else if (Object.is(p, 0)) positive++;
    }
    return [negative, positive];
}

function pairs(a, n) {
    let negative = 0;
    for (let k = 0; k < n; k++) {
        for (let i = 0; i < a.length; i++) {
            if (Object.is(a[i] * a[a.length - 1 - i], -0)) negative++;
        }
    }
    return negative;
}

function zeroSquares(n) {
    let negative = 0, positive = 0;
    for (let i = 0; i < n; i++) {
        const z = i & 0;
        const p = z * z;
        if (Object.is(p, -0)) negative++;
        if (1 / p === Infinity) positive++;
    }
    return [negative, positive];
}

console.log(JSON.stringify([squares(20000), byZero(20000), pairs([-3, 0, 5, 0, -1, 2, 0], 5000), zeroSquares(20000)]));
