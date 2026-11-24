function recursive(n) {
    if (n < 0) return recursive(-n);
    let hits = 0;
    for (let i = 0; i < n; i++) {
        if (recursive) hits++;
    }
    return hits;
}
export const run = recursive;

// These methods share bytecode, not a closure. A captured class can also be
// rebound while compiled callers of the original method are still live.
function family(leaf) {
    let Held;
    class Member {
        static count(n) {
            return n === 0 ? leaf : Held.count(n - 1) + 1;
        }
    }
    Held = Member;
    return {count: Member.count, change(value) { Held = value; }};
}

export function classCells(n) {
    const a = family(1), b = family(2);
    let sum = 0;
    for (let i = 0; i < n; i++) {
        sum += (i % 2 === 0 ? a : b).count(3);
    }
    a.change({count(n) { return n + 100; }});
    return sum + a.count(3) + b.count(3);
}
