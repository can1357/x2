// RUN: %tiers %s

const a = [1, 2];
a[-0] = 3;
a[-1] = 7;
a[1.5] = 11;
a[NaN] = 13;
a[4294967295] = 17;
a["4294967296"] = 19;
// STDOUT: 2 3 7 7 true true
console.log(a.length, a[0], a[-1], a[0-1], "-1" in a, -1 in a);
// STDOUT: 11 13 17 19
console.log(a["1.5"], a["NaN"], a["4294967295"], a[4294967296]);
function sum(a, j) {
    let n = 0;
    for (let i = 0; i < 80; i++) n += a[j];
    return n;
}
// STDOUT: 240 560 880 1040 1360
console.log(sum(a, 0), sum(a, -1), sum(a, 1.5), sum(a, NaN), sum(a, 4294967295));
