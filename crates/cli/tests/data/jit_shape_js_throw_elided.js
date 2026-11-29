// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_throw_elided.js.out

// Throws whose `catch` clause cannot observe the error: the trace builds no error and raises
// nothing (jit.md §11 "Elided exceptions").

// The clause filters by class and ignores the error.
function filtered() {
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            if (i & 1) {
                throw new RangeError(i);
            }
        } catch (e) {
            if (!(e instanceof RangeError)) {
                throw e;
            }
            n += 1;
        }
    }
    return n;
}

// The error comes through inlined frames.
function deep(i) {
    const x = i * 2;
    throw new RangeError(x);
}

function mid(i) {
    const y = i + 1;
    return deep(i);
}

function frames() {
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            mid(i);
        } catch (e) {
            if (!(e instanceof RangeError)) {
                throw e;
            }
            n += 1;
        }
    }
    return n;
}

// No binding, and a binding the clause never reads.
function unread() {
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            throw new TypeError("no");
        } catch {
            n += 2;
        }
        try {
            throw new Error();
        } catch (e) {
            n += 1;
        }
    }
    return n;
}

// Two classes, one clause telling them apart.
function sorted() {
    let ranges = 0;
    let types = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            if (i % 3) {
                throw new RangeError(i);
            }
            throw new TypeError(i);
        } catch (e) {
            if (e instanceof RangeError) {
                ranges += 1;
            } else if (e instanceof TypeError) {
                types += 1;
            } else {
                throw e;
            }
        }
    }
    return ranges + "/" + types;
}

console.log(filtered(), frames(), unread(), sorted());
