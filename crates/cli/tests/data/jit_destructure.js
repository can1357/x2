// Array destructuring, `for … of`, spreads and `for … in` in hot loops, then with
// `Array.prototype[Symbol.iterator]` replaced and restored: every tier prints the same as node.
const N = 3000;

function literalSwap() {
    let a = 0;
    let b = 1;
    for (let i = 0; i < N; i++) {
        [a, b] = [b, (a + b) % 1000003];
    }
    return a;
}

function arrayVariable() {
    let s = 0;
    for (let i = 0; i < N; i++) {
        const pair = [i, i * 2];
        const [x, y] = pair;
        s = (s + x + y) % 1000003;
    }
    return s;
}

function patterns() {
    let a = 1, b = 2, c = 3, s = 0;
    const o = { x: 0, y: 0 };
    for (let i = 0; i < N; i++) {
        [a, [b, c]] = [b, [c, (a + b) % 1009]];
        const [x, , y] = [c, a, b];
        const [h, ...rest] = [i, a, b];
        const [p = 5, q = 6, r] = [i % 2 ? undefined : i];
        [o.x, o["y"]] = [x, y];
        s = (s + x + y + h + rest.length + rest[1] + p + q + (r === undefined ? 1 : 0) + o.x + o.y) % 1000003;
    }
    return [a, b, c, s];
}

function iterate() {
    const arr = [];
    for (let i = 0; i < 50; i++) arr.push(i);
    const text = "ab\u{1F600}c";
    const map = new Map([[1, "one"], [2, "two"]]);
    const set = new Set([3, 4, 5]);
    const object = { k: 1, l: 2, m: 3 };
    let s = 0, chars = "", keys = "";
    for (let i = 0; i < 200; i++) {
        for (const v of arr) s = (s + v) % 1000003;
        for (const ch of text) chars = i === 0 ? chars + ch : chars;
        for (const [k, v] of map) s = (s + k + v.length) % 1000003;
        for (const v of set) s = (s + v) % 1000003;
        for (const k in object) keys = i === 0 ? keys + k : keys;
        for (const k in arr) s = (s + Number(k)) % 1000003;
        const spread = [...arr, i, ..."xy"];
        s = (s + spread.length + spread[50]) % 1000003;
    }
    return [s, chars, keys];
}

function holes() {
    const sparse = [1, , 3];
    let seen = "";
    for (const v of sparse) seen += String(v) + ";";
    const [x, y, z] = sparse;
    return seen + [x, y, z].join(",");
}

console.log(literalSwap());
console.log(arrayVariable());
console.log(patterns().join(" "));
console.log(iterate().join(" "));
console.log(holes());

Array.prototype[1] = "proto";
console.log(holes());
delete Array.prototype[1];

const original = Array.prototype[Symbol.iterator];
let calls = 0;
Array.prototype[Symbol.iterator] = function* () {
    calls++;
    yield "patched";
    yield* original.call(this);
};
console.log(literalSwap(), arrayVariable(), calls > 0);
const [first, second] = [1, 2];
console.log(first, second, [...[7, 8]].join(","));
let looped = "";
for (const v of [9]) looped += v;
console.log(looped);
Array.prototype[Symbol.iterator] = original;
calls = 0;
console.log(literalSwap(), arrayVariable(), patterns().join(" "), calls);
