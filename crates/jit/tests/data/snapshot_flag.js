export function sum(n) {
    const descending = n < 0;
    let total = 0;
    for (let i = 0; i < n; i++) {
        if ((i < 0) === descending) total++;
    }
    return total;
}

// The slice can collect while `ch` is dead. A guard on the subsequent indexed
// read must be able to resume it without restoring the old `ch`.
export function firstCharCount(n) {
    const text = "abcdefgh";
    let total = 0;
    for (let i = 0; i < n; i++) {
        const tail = text.slice(i & 1);
        const ch = tail[0];
        if (ch === "a") total++;
    }
    return total;
}
