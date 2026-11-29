// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// STDOUT: ../ok.out

const make = n => function (x, y) { return this.k + n + x + (y === undefined ? 0 : y); };
function loop(f) {
    let sum = 0;
    for (let i = 0; i < 200; ++i) sum += f.call({k:1}, i);
    return sum;
}
const a = make(2), b = make(4);
if (loop(a) !== 20500 || loop(b) !== 20900) throw Error("target or this");
a.call = () => 7;
if (loop(a) !== 1400) throw Error("shadowed call");
console.log("ok");
