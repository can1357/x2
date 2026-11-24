function classify(x) {
    let score = 0;
    for (let i = 0; i < 40; i++) {
        if (isFinite(x)) score++;
        if (isNaN(x)) score += 2;
    }
    return score;
}

for (const [x, score] of [[-0, 40], [NaN, 80], [Infinity, 0], [-Infinity, 0], [5e-324, 40], [7, 40], ["1", 40], [undefined, 80]]) {
    if (classify(x) !== score) throw new Error(`wrong classification for ${x}`);
}
let calls = 0;
if (classify({ valueOf() { calls++; return NaN; } }) !== 80 || calls !== 80) {
    throw new Error("expected one coercion per predicate call");
}
globalThis.isNaN = isFinite;
if (classify(0.5) !== 120) throw new Error("stale predicate after rebinding");
console.log("predicates ok");
