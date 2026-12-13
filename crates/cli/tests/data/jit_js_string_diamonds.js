// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: lev 4536
// STDOUT: selects 12221 -417
// STDOUT: words 3428
// STDOUT: wrap 204571 695148
// STDOUT: swapped 5433100
// STDOUT: js string diamonds ok

// A `?:` on the (in)equality of two strings the lowering reduces to integers (one-character
// strings' units, lengths, words) becomes a SELECT; the DP's `Math.min` recurrence runs in
// `i64` with the element stored the iteration before combined last, its guard on `Math.min`
// hoisted past the typed-array stores.

function lev(s1, s2) {
    if (s1 === s2) return 0;
    if (s1.length > s2.length) [s1, s2] = [s2, s1];
    const m = s1.length, n = s2.length;
    const prev = new Uint32Array(m + 1), curr = new Uint32Array(m + 1);
    for (let i = 0; i <= m; i++) prev[i] = i;
    for (let j = 1; j <= n; j++) {
        curr[0] = j;
        for (let i = 1; i <= m; i++) {
            const cost = s1[i - 1] === s2[j - 1] ? 0 : 1;
            curr[i] = Math.min(prev[i] + 1, Math.min(curr[i - 1] + 1, prev[i - 1] + cost));
        }
        prev.set(curr);
    }
    return prev[m];
}

// Short and long (64 units or more), sliced, Latin-1 and UTF-16 strings.
const padded = "  " + "kitten".repeat(15) + "sitting".repeat(3) + "  ";
const words = ["kitten", "sitting", "", "a", "flaw", "lawn", padded.trim(), "sitting".repeat(12).slice(3),
    "kitten".repeat(11), "k€tten", "kïtten"];
let total = 0;
for (const x of words) for (const y of words) total += lev(x, y);
console.log("lev", total);

function selects(a, b) {
    let s = 0, t = 0;
    for (let i = 0; i < a.length; i++) {
        const x = a[i], y = b[i % b.length];
        s += x === y ? 1 : 2;
        s += x !== y ? 4 : 8;
        s += x == "e" ? 16 : 32;
        s += x != y ? 64 : 128;
        t += "t" === x ? 3 : -7;
    }
    return [s, t];
}
console.log("selects", ...selects(words[6], words[7]));

function wordSelects(list) {
    let s = 0;
    for (let i = 0; i < list.length; i++) {
        for (let j = 0; j < list.length; j++) {
            s += list[i] === list[j] ? 1 : 0;
            s += list[i] !== "" ? 2 : 5;
            s += list[i] === "kitten" ? 11 : 13;
        }
    }
    return s;
}
console.log("words", wordSelects(words.concat(words.slice(0, 4))));

// Sums reach 2 ** 32 (stored as 0) and below -2 ** 31 (wrapped by the Int32Array).
function wrap(n) {
    const a = new Uint32Array(n), lo = new Uint32Array(n);
    const c = new Int32Array(n), hi = new Int32Array(n);
    for (let i = 0; i < n; i++) {
        a[i] = 0xffffffff - (i % 3);
        c[i] = (Math.imul(i, 0x9e3779b1) >> 9) - 0x7fffff00;
    }
    lo[0] = a[0];
    hi[0] = c[0];
    for (let i = 1; i < n; i++) {
        lo[i] = Math.min(a[i] + 1, Math.min(lo[i - 1] + 1, a[i - 1] + (i & 1)));
        hi[i] = Math.max(c[i] - 3, Math.max(hi[i - 1] - 1, c[i - 1] - (i % 5)));
    }
    let s = 0, t = 0;
    for (let i = 0; i < n; i++) {
        s = (s + lo[i]) % 1000003;
        t = (t + hi[i]) % 1000003;
    }
    return [s, t];
}
console.log("wrap", ...wrap(500));

function swapped(n) {
    const out = new Uint32Array(n);
    const real = Math.min;
    let s = 0;
    for (let i = 1; i < n; i++) {
        if (i === n >> 1) Math.min = (p, q) => p + q;
        out[i] = Math.min(out[i - 1] + 1, i);
        s += out[i];
    }
    Math.min = real;
    return s;
}
console.log("swapped", swapped(400));
console.log("js string diamonds ok");
