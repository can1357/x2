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
