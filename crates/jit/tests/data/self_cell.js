function recursive(n) {
    if (n < 0) return recursive(-n);
    let hits = 0;
    for (let i = 0; i < n; i++) {
        if (recursive) hits++;
    }
    return hits;
}
export const run = recursive;
