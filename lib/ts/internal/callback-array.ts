// Private implementation of large Array.prototype callback traversals. Validation,
// species and output allocation happen in the native wrapper. Never consult a
// mutable global, prototype method, or the callback's own `call` property here.
type ArrayValue = any;
type Visitor = (value: ArrayValue, index: number, source: ArrayValue[]) => ArrayValue;
type DefineIndex = (result: ArrayValue[], index: number, value: ArrayValue) => void;

// The native method and trace guard already validated a singleton with an own
// data element, default species and no thisArg. The bytecode frame preserves
// `value` if the callback mutates its source; a side exit never replays it.
export function filterOne(source: ArrayValue[], cb: Visitor): ArrayValue[] {
    const value = source[0];
    return cb(value, 0, source) ? [value] : [];
}

export function map(source: ArrayValue[], length: number, cb: Visitor, out: ArrayValue[], put: DefineIndex): void {
    for (let i = 0; i < length; ++i) {
        if (i in source) put(out, i, cb(source[i], i, source));
    }
}

export function filter(source: ArrayValue[], length: number, cb: Visitor, out: ArrayValue[], append: (out: ArrayValue[], value: ArrayValue) => void): void {
    for (let i = 0; i < length; ++i) {
        if (!(i in source)) continue;
        const value = source[i];
        if (cb(value, i, source)) append(out, value);
    }
}

export function flatMap(
    source: ArrayValue[], length: number, cb: Visitor, out: ArrayValue[],
    append: (out: ArrayValue[], value: ArrayValue) => void,
    isArray: (value: ArrayValue) => boolean,
    flatten: (out: ArrayValue[], value: ArrayValue) => void,
): void {
    for (let i = 0; i < length; ++i) {
        if (!(i in source)) continue;
        const mapped = cb(source[i], i, source);
        if (isArray(mapped)) flatten(out, mapped);
        else append(out, mapped);
    }
}

export function forEach(source: ArrayValue[], length: number, cb: Visitor): void {
    for (let i = 0; i < length; ++i) {
        if (i in source) cb(source[i], i, source);
    }
}

export function find(source: ArrayValue[], length: number, cb: Visitor, reverse: boolean, byIndex: boolean): ArrayValue {
    for (let i = 0; i < length; ++i) {
        const index = reverse ? length - 1 - i : i;
        // find* visits holes and retains the pre-callback value for its result.
        const value = source[index];
        if (cb(value, index, source)) return byIndex ? index : value;
    }
    return byIndex ? -1 : undefined;
}

export function test(source: ArrayValue[], length: number, cb: Visitor, match: boolean): boolean {
    for (let i = 0; i < length; ++i) {
        if (i in source && !!cb(source[i], i, source) === match) return match;
    }
    return !match;
}

export function reduce(source: ArrayValue[], start: number, stop: number, reverse: boolean, cb: Function, acc: ArrayValue): ArrayValue {
    for (let i = start; i < stop; ++i) {
        const index = reverse ? stop - 1 - (i - start) : i;
        if (index in source) acc = cb(acc, source[index], index, source);
    }
    return acc;
}
