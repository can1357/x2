// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

// An ES module by its syntax: Bun runs a `.mjs` file without any as sloppy CommonJS.
export {};

function check(ok, message) { if (!ok) throw new Error(message); }
function read() { return this; }
function capture() { return () => this; }
check(capture().call(123) === undefined && capture.call(null).call(123) === null, 'arrows retain a strict lexical receiver');
check(read() === undefined && read.call(5) === 5 && read.apply(null) === null, 'ES module functions are strict');
const dynamic = Function('return this');
check(dynamic() === globalThis && dynamic.call(5) instanceof Number, 'Function does not inherit caller strictness');
const indirect = (0, eval)('(function() { return this })');
check(indirect.apply(null) === globalThis, 'indirect eval does not inherit caller strictness');

function loop() {
    const args = [];
    let total = 0;
    for (let i = 0; i < 40; ++i) {
        total += read() === undefined ? 1 : 0;
        total += read.call(i) === i ? 1 : 0;
        total += read.apply(null, args) === null ? 1 : 0;
    }
    return total;
}
check(loop() === 120, 'hot calls keep strict receivers');

// STDOUT: ESM this ok
console.log('ESM this ok');
