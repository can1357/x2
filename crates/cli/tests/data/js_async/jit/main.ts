// RUN: --jit=on --jit-hotloop=4 %s

const asyncArrow = async (i: number) => i * 2;
let promises = 0;
for (let i = 0; i < 100000; i++) { if (asyncArrow(i) instanceof Promise) promises++; }
async function* gen(n: number) { yield n; }
let generators = 0;
for (let i = 0; i < 20000; i++) { if (typeof gen(i).next === "function") generators++; }
let sum = 0;
for (let i = 0; i < 20000; i++) sum += await asyncArrow(i);
// STDOUT: 100000 20000 399980000
console.log(promises, generators, sum);
