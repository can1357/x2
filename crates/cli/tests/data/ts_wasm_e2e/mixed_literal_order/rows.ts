export const row = { x: 0 }, first = Symbol("tag"), second = Symbol("tag");
export function jsKeys() {
    const keys = Reflect.ownKeys(row);
    return keys.length === 5 && keys[0] === "1" && keys[1] === "x" && keys[2] === "y"
        && keys[3] === first && keys[4] === second;
}
export function tag() {
    Object.defineProperty(row, second, { value: 4, configurable: true, writable: true });
}
