export function entries() {
    return new Map([[1, 11], [2, 12], [3, 13], [4, 14]]);
}
export function walk(rows, visit) {
    let sum = 0;
    for (const [k, v] of rows) { visit(k); sum += k * 100 + v; }
    return sum;
}
