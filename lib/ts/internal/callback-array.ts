// Private implementation of large Array.prototype callback traversals. Validation,
// species and output allocation happen in the native wrapper. Never consult a
// mutable global, prototype method, or the callback's own `call` property here.
type ArrayValue = any;
type Visitor = (value: ArrayValue, index: number, source: ArrayValue[]) => ArrayValue;
type DefineIndex = (result: ArrayValue[], index: number, value: ArrayValue) => void;

// Window bodies: a trace runs one in place of the native call `source.method(cb)`, its
// receiver and callback straight from the call window. The recorder proved `source` an
// array (with the default species for map and filter), `cb` an ordinary function and no
// thisArg. The length is read once, as the native reads it; the bytecode frames keep each
// visited value if the callback mutates its source, and a side exit resumes the loop
// without replaying a callback.
let defineResult: DefineIndex;
let appendResult: (out: ArrayValue[], value: ArrayValue) => void;
let newResult: (length: number) => ArrayValue[];

/** Hands the window bodies the native result writers; the runtime calls it once, at load. */
export function bindResultWriters(
    define: DefineIndex,
    append: (out: ArrayValue[], value: ArrayValue) => void,
    create: (length: number) => ArrayValue[],
): void {
    defineResult = define;
    appendResult = append;
    newResult = create;
}

export function findIn(source: ArrayValue[], cb: Visitor): ArrayValue {
    const length = source.length;
    for (let i = 0; i < length; ++i) {
        const value = source[i];
        if (cb(value, i, source)) return value;
    }
    return undefined;
}

export function findIndexIn(source: ArrayValue[], cb: Visitor): number {
    const length = source.length;
    for (let i = 0; i < length; ++i) {
        if (cb(source[i], i, source)) return i;
    }
    return -1;
}

export function findLastIn(source: ArrayValue[], cb: Visitor): ArrayValue {
    for (let i = source.length - 1; i >= 0; --i) {
        const value = source[i];
        if (cb(value, i, source)) return value;
    }
    return undefined;
}

export function findLastIndexIn(source: ArrayValue[], cb: Visitor): number {
    for (let i = source.length - 1; i >= 0; --i) {
        if (cb(source[i], i, source)) return i;
    }
    return -1;
}

export function someIn(source: ArrayValue[], cb: Visitor): boolean {
    const length = source.length;
    for (let i = 0; i < length; ++i) {
        if (i in source && cb(source[i], i, source)) return true;
    }
    return false;
}

export function everyIn(source: ArrayValue[], cb: Visitor): boolean {
    const length = source.length;
    for (let i = 0; i < length; ++i) {
        if (i in source && !cb(source[i], i, source)) return false;
    }
    return true;
}

export function forEachIn(source: ArrayValue[], cb: Visitor): undefined {
    const length = source.length;
    for (let i = 0; i < length; ++i) {
        if (i in source) cb(source[i], i, source);
    }
    return undefined;
}

export function mapIn(source: ArrayValue[], cb: Visitor): ArrayValue[] {
    const length = source.length;
    const out = newResult(length);
    for (let i = 0; i < length; ++i) {
        if (i in source) defineResult(out, i, cb(source[i], i, source));
    }
    // Trailing holes: ArraySpeciesCreate made the result `length` long.
    if (out.length !== length) out.length = length;
    return out;
}

export function filterIn(source: ArrayValue[], cb: Visitor): ArrayValue[] {
    const length = source.length;
    const out = newResult(length);
    for (let i = 0; i < length; ++i) {
        if (!(i in source)) continue;
        const value = source[i];
        if (cb(value, i, source)) appendResult(out, value);
    }
    return out;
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
