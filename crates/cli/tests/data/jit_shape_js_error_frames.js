// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_error_frames.js.out

// `new RangeError(i)` thrown from inside inlined calls on every pass of a hot loop.
function d(i) {
    throw new RangeError(i);
}

function c(i) {
    return d(i);
}

function main() {
    let n = 0;
    let frames = "";
    for (let i = 0; i < 20000; i++) {
        try {
            c(i);
        } catch (e) {
            n += e.message.length;
            if (i === 19999) {
                frames = e.stack.split("\n").slice(1, 4).map((line) => line.trim().split(" ")[1]).join(">");
            }
        }
    }
    console.log(n, frames);
}
main();
