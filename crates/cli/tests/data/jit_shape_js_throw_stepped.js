// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_throw_stepped.js.out

// The clause adds an object with `valueOf`: a step through the interpreter, which the window
// of an elided throw cannot hold and only the recording finds. The clause is then recorded
// without the elision instead of being given up again and again.
function main() {
    const step = {
        valueOf() {
            return 2;
        },
    };
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            throw new RangeError(i);
        } catch {
            n = n + step;
        }
    }
    console.log(n);
}
main();
