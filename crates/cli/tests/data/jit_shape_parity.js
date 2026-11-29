// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_parity.js.out

// The JavaScript twin of jit_shape_parity.py: a counted loop branching on the counter's
// parity, recorded in a group of an even number of iterations.
function main() {
    let t = 0, u = 0;
    for (let i = 0; i < 20000; i++) {
        u = u + 1; u = u + 1; u = u + 1; u = u + 1; u = u + 1; u = u + 1; u = u + 1;
        u = u + 1; u = u + 1; u = u + 1; u = u + 1; u = u + 1; u = u + 1; u = u + 1;
        if (i & 1) { t += 3; } else { t -= 1; }
    }
    console.log(t, u);
}
main();
