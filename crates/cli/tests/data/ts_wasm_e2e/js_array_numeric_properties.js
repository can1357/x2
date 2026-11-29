// RUN: %tiers %s
// STDOUT: js_array_numeric_properties.out

const a = [1, 2];
a[-0] = 3;
a[-1] = 7;
a[1.5] = 11;
a[NaN] = 13;
a[4294967295] = 17;
a["4294967296"] = 19;
console.log(a.length, a[0], a[-1], a[0-1], "-1" in a, -1 in a);
console.log(a["1.5"], a["NaN"], a["4294967295"], a[4294967296]);
function sum(a, j) {
    let n = 0;
    for (let i = 0; i < 80; i++) n += a[j];
    return n;
}
console.log(sum(a, 0), sum(a, -1), sum(a, 1.5), sum(a, NaN), sum(a, 4294967295));
