// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=on %s
// STDOUT: main.out

const proto = Promise.prototype;
const builtin = Object.getOwnPropertyDescriptor(proto, "then");
function patched(label) {
    return function (fulfilled, rejected) {
        console.log(label);
        return builtin.value.call(this, fulfilled, rejected);
    };
}
async function* source() {
    await 0;
    yield 1;
    yield 2;
}
async function run(label) {
    for await (const n of source()) {
        console.log(label, n);
        if (label === "between iterations" && n === 1) proto.then = patched("between then");
    }
    await new Promise(resolve => Promise.resolve().then(resolve));
}
async function main() {
    class SubPromise extends Promise {}
    SubPromise.prototype.then = patched("subclass then");
    for (const label of ["same shape", "new shape", "accessor", "subclass", "between iterations"]) {
        if (label === "same shape" || label === "new shape") proto.then = patched(label + " then");
        if (label === "new shape") proto.extra = true;
        if (label === "accessor") {
            delete proto.then;
            Object.defineProperty(proto, "then", {
                configurable: true,
                get() { console.log("then getter"); return patched("accessor then"); }
            });
        }
        await run(label);
        delete proto.extra;
        Object.defineProperty(proto, "then", builtin);
    }
}
main();
