export const obj = { x: 2, count: 0 };
export function run(n: number) {
    let total = 0;
    for (let i = 0; i < n; i++) total += obj.x;
    return total;
}
export function define() {
    Object.defineProperty(obj, "x", {
        configurable: true,
        get() { this.count++; return 3; }
    });
}
export function keepPrototype() {
    Object.setPrototypeOf(obj, { marker: 42 });
}
export function inherited() { return obj.marker; }
export function copy() {
    const key = Symbol("key");
    const source = { get x() { this.count++; return 4; }, [key]: 2, count: 0 };
    const { x, ...rest } = source;
    const copy = { ...source };
    return x === 4 && !("x" in rest) && rest[key] === 2 && copy.x === 4
        && copy[key] === 2 && source.count === 2;
}
