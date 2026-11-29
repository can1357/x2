// RUN: --jit=on --jit-hotloop=3 --gc-stress %s

function row(i) {
    return [...[Math.round(i)], ...[Math.round(i)]];
}

let sum = 0;
for (let i = 0; i < 2000; i++) sum += row(i).length;
// STDOUT: 4000
console.log(sum);
