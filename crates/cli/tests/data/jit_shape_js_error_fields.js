// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 35 224291674
// STDOUT: Error|"7"|Error: 7|true|true|Error: 7
// STDOUT: Error|"outer"|Error: outer|true|true|Error: outer 5
// STDOUT: message 0 3999 2 3

// Every built-in Error class constructed in a hot loop has the same fields under every tier:
// the count of distinct descriptions, a hash of them all, and two of them.
const classes = [Error, TypeError, RangeError, ReferenceError, SyntaxError, URIError, EvalError];
const messages = [7, 2.5, true, "text", undefined];

function describe(e, C) {
    return [
        e.name,
        JSON.stringify(e.message),
        String(e),
        e instanceof C,
        e instanceof Error,
        e.stack.split("\n")[0],
    ].join("|");
}

function main() {
    const seen = new Set();
    let sample = "";
    for (let i = 0; i < 4000; i++) {
        const C = classes[i % classes.length];
        const message = messages[i % messages.length];
        const e = message === undefined ? new C() : new C(message);
        const line = describe(e, C);
        seen.add(line);
        if (i === 3990) {
            sample = line;
        }
    }
    const outer = new Error("outer", { cause: 5 });
    let hash = 5381;
    for (const line of [...seen].sort()) {
        for (let k = 0; k < line.length; k++) {
            hash = (hash * 33 + line.charCodeAt(k)) % 1000000007;
        }
    }
    console.log(seen.size, hash);
    console.log(sample);
    console.log(describe(outer, Error), outer.cause);
}
main();

// Keep errors from either side of a stack-limit change alive. Mutating the descriptor
// on one copy of the constructor's layout must not modify another copy's properties.
function independent() {
    const previous = Error.stackTraceLimit;
    Error.stackTraceLimit = 1;
    let first, last;
    for (let i = 0; i < 4000; i++) {
        if (i === 2000) Error.stackTraceLimit = 2;
        const e = new RangeError(i);
        if (i === 1999) first = e;
        last = e;
    }
    Error.stackTraceLimit = previous;
    Object.defineProperty(first, "message", { enumerable: true, value: "changed" });
    console.log(Object.keys(first).join(","), Object.keys(last).length, last.message,
        first.stack.split("\n").length, last.stack.split("\n").length);
}
independent();
