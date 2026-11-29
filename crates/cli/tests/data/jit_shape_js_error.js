// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_error.js.out

// `new RangeError(i)` thrown on every pass of a hot loop: the trace constructs each error
// itself, so no guard after the `new` fails.
function main() {
    let n = 0;
    for (let i = 0; i < 20000; i++) {
        try {
            throw new RangeError(i);
        } catch (e) {
            n += e.message.length;
        }
    }
    console.log(n);
}
main();
