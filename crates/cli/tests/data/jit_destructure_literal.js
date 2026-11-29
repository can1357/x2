// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: jit_destructure_literal.js.out

// A destructured array literal and a destructured fresh array: no interpreter step, and the
// literal is never made.
function literal() {
    let a = 0;
    let b = 1;
    for (let i = 0; i < 2000; i++) {
        [a, b] = [b, (a + b) % 1000003];
    }
    return a;
}

function fresh() {
    let s = 0;
    for (let i = 0; i < 2000; i++) {
        const pair = [i, i + 1];
        const [x, y] = pair;
        s = (s + x * y) % 1000003;
    }
    return s;
}

console.log(literal());
console.log(fresh());
