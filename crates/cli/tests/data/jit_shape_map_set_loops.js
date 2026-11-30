// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 2970000 1980000

// `for … of` over a Map (its entries, keys and values) and a Set: the iterators step in IR,
// with no generic interpreter step or table-iterator call.
function loops(m, s, rounds) {
    let pairs = 0, members = 0;
    for (let r = 0; r < rounds; r++) {
        for (const [k, v] of m) pairs += k + v;
        for (const k of m.keys()) pairs += k;
        for (const v of m.values()) pairs += v;
        for (const x of s) members += x;
    }
    return `${pairs} ${members}`;
}
const m = new Map(), s = new Set();
for (let i = 0; i < 10; i++) { m.set(i, i * 2); s.add(i * 4); }
console.log(loops(m, s, 11000));
