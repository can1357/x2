// RUN: --jit=off %s
// RUN: --jit=on --jit-hotloop=2 %s

const vals = [1.0, 0.0, -0.0, NaN, 2.5];
let truthy = 0;
let falsy = 0;
for (let i = 0; i < 1000; i++) {
    const v = vals[i % 5];
    if (v) truthy++; else falsy++;
    while (v && false) {}
}
// STDOUT: 400 600
console.log(truthy, falsy);
