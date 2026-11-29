// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 20000/10000 20000/10000 70368744187664 30000/10000 30000
// STDOUT: 30000:29999:true:RangeError: 29999
// STDOUT: 30000:29999 15000/15000 10000/20000/30000
// STDOUT: undefined,c0c1c2,r,0,2,outer,f,t,ab,a
// STDOUT: 30000

// Throws in hot loops whose error is observed after all, or stops being unobservable while
// the loop runs: every line is node's under every tier (jit.md §11 "Elided exceptions").

// The class the clause names is replaced while the loop runs: the clause's guard fails
// inside the elided window and the interpreter throws for real.
function rebound() {
    const original = globalThis.RangeError;
    let matched = 0;
    let passed = 0;
    for (let i = 0; i < 30000; i++) {
        if (i === 20000) {
            globalThis.RangeError = class Other {};
        }
        try {
            try {
                throw new original(i);
            } catch (e) {
                if (!(e instanceof RangeError)) {
                    throw e;
                }
                matched += 1;
            }
        } catch (e) {
            passed += e instanceof original ? 1 : 0;
        }
    }
    globalThis.RangeError = original;
    return matched + "/" + passed;
}

// `Symbol.hasInstance` appears on the class while the loop runs.
function hooked() {
    let matched = 0;
    let refused = 0;
    for (let i = 0; i < 30000; i++) {
        if (i === 20000) {
            Object.defineProperty(EvalError, Symbol.hasInstance, { value: () => false, configurable: true });
        }
        try {
            try {
                throw new EvalError(i);
            } catch (e) {
                if (!(e instanceof EvalError)) {
                    throw e;
                }
                matched += 1;
            }
        } catch {
            refused += 1;
        }
    }
    delete EvalError[Symbol.hasInstance];
    return matched + "/" + refused;
}

// The clause's own arithmetic leaves the small-integer range inside the window.
function overflow() {
    let big = 2 ** 46 - 20000;
    for (let i = 0; i < 30000; i++) {
        try {
            throw new RangeError("x");
        } catch {
            big += 1;
        }
    }
    return big;
}

// The message turns into an object whose conversion has an effect: each construction must
// run it.
function coerced() {
    let calls = 0;
    let n = 0;
    const loud = {
        toString() {
            calls += 1;
            return "m";
        },
    };
    for (let i = 0; i < 30000; i++) {
        const message = i < 20000 ? i : loud;
        try {
            throw new RangeError(message);
        } catch {
            n += 1;
        }
    }
    return n + "/" + calls;
}

// The message changes kind, and the stack limit changes, while the loop runs.
function retyped() {
    const previous = Error.stackTraceLimit;
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        if (i === 25000) {
            Error.stackTraceLimit = 0;
        }
        const message = i < 20000 ? i : "late" + i;
        try {
            throw new RangeError(message);
        } catch {
            n += 1;
        }
    }
    Error.stackTraceLimit = previous;
    return n;
}

// The clause keeps the error.
function kept() {
    let last = null;
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            throw new RangeError(i);
        } catch (e) {
            last = e;
            n += 1;
        }
    }
    return [n, last.message, last instanceof RangeError, last.stack.split("\n")[0]].join(":");
}

// The clause reads the error on a branch taken once, late.
function late() {
    let text = "";
    let n = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            throw new RangeError(i);
        } catch (e) {
            n += 1;
            if (i === 29999) {
                text = e.message;
            }
        }
    }
    return n + ":" + text;
}

// A class of the program's own, and a clause testing against it.
class Custom extends Error {}

function custom() {
    let customs = 0;
    let ranges = 0;
    for (let i = 0; i < 30000; i++) {
        try {
            if (i % 2) {
                throw new Custom("c");
            }
            throw new RangeError("r");
        } catch (e) {
            if (e instanceof Custom) {
                customs += 1;
            } else {
                ranges += 1;
            }
        }
    }
    return customs + "/" + ranges;
}

// Elided throws inside a generator and an async function.
function* counting(limit) {
    let n = 0;
    for (let i = 0; i < limit; i++) {
        try {
            throw new RangeError(i);
        } catch {
            n += 1;
        }
        if (i % 10000 === 9999) {
            yield n;
        }
    }
}

async function awaiting(limit) {
    let n = 0;
    for (let i = 0; i < limit; i++) {
        try {
            throw new RangeError(i);
        } catch {
            n += 1;
        }
        if (i % 10000 === 9999) {
            await null;
        }
    }
    return n;
}

// The parameter of a `catch` clause does not outlive the clause, and nothing else changes.
function scoping() {
    const out = [];
    (function () {
        try {
            throw 1;
        } catch (e) {
            var e = 2;
        }
        out.push(typeof e);
    })();
    const readers = [];
    for (let i = 0; i < 3; i++) {
        try {
            throw new Error("c" + i);
        } catch (e) {
            readers.push(() => e.message);
        }
    }
    out.push(readers.map((read) => read()).join(""));
    out.push(
        (function () {
            try {
                throw new RangeError("r");
            } catch (e) {
                return e;
            }
        })().message,
    );
    let e = "outer";
    for (let i = 0; i < 4; i++) {
        try {
            throw i;
        } catch (e) {
            if (i === 1) {
                continue;
            }
            if (i === 3) {
                break;
            }
            out.push(e);
        }
    }
    out.push(e);
    try {
        try {
            throw new TypeError("t");
        } catch (e) {
            throw e;
        } finally {
            out.push("f");
        }
    } catch (e) {
        out.push(e.message);
    }
    try {
        throw "a";
    } catch (e) {
        try {
            throw e + "b";
        } catch (e) {
            out.push(e);
        }
        out.push(e);
    }
    return out.join(",");
}

console.log(rebound(), hooked(), overflow(), coerced(), retyped());
console.log(kept());
console.log(late(), custom(), [...counting(30000)].join("/"));
console.log(scoping());
awaiting(30000).then((n) => console.log(n));
