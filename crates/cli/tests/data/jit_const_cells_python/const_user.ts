const factor = 3;
export function weighted(n: number): number {
    let s = 0;
    for (let i = 0; i < n; i++) s += i * factor;
    return s;
}
export function reader(): number { return factor; }
