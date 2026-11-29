const bytes = new Uint8Array(64);
const signed = new Int8Array(bytes.buffer, 8, 16);
const shorts = new Int16Array(16);
const words = new Uint32Array(16);
const ints = new Int32Array(16);
const doubles = new Float64Array(16);
const clamped = new Uint8ClampedArray(8);
class Bytes extends Uint8Array {}
const sub = new Bytes(16);

export function elements(n) {
    let good = 0;
    for (let i = 0; i < n; i++) {
        const j = i & 15;
        const b = (i * 7 + 0x80) & 255;
        bytes[j + 8] = i * 7 + 0x80;
        shorts[j] = i * -300;
        words[j] = i * -3;
        ints[j] = i * 0x10000001;
        doubles[j] = i + 0.25;
        clamped[j & 7] = i * 5 - 100;
        sub[j] = i + 256;
        bytes[200] = 9;
        bytes[-3] = 9;
        if (signed[j] === (b > 127 ? b - 256 : b)
            && bytes[j + 8] === b
            && shorts[j] === ((i * -300) << 16) >> 16
            && words[j] === (i * -3) >>> 0
            && ints[j] === ((i * 0x10000001) | 0)
            && doubles[j] === i + 0.25
            && clamped[j & 7] === Math.min(255, Math.max(0, i * 5 - 100))
            && sub[j] === (i & 255)
            && bytes[64 + j] === undefined
            && bytes[-1] === undefined
            && bytes.length === 64 && doubles.byteLength === 128 && signed.byteOffset === 8) {
            good++;
        }
    }
    return good;
}

export function detaching(n) {
    const view = new Uint8Array(new ArrayBuffer(8));
    let seen = 0;
    for (let i = 0; i < n; i++) {
        if (i === n >> 1) view.buffer.transfer();
        view[i & 7] = i;
        if (view[i & 7] === i) seen++;
        if (view[i & 7] === undefined && view.length === 0) seen += 1000;
    }
    return seen;
}

export function nans(n) {
    // +signalling NaN, +0, a negative quiet NaN whose payload looks like a heap tag, -0.
    const words = new Uint32Array([1, 0x7ff00000, 0, 0, 1, 0xfffc1234, 0, 0x80000000]);
    const floats = new Float64Array(words.buffer);
    const out = new Float64Array(1);
    const bits = new Uint32Array(out.buffer);
    let count = 0;
    for (let i = 0; i < n; i++) {
        const x = floats[i & 3];
        out[0] = x;
        if (x !== x) {
            // A stored NaN's payload is implementation-defined (a trace keeps it); the
            // element stays a NaN of the same sign.
            const nan = (bits[1] & 0x7ff00000) === 0x7ff00000 && (bits[0] | (bits[1] & 0xfffff)) !== 0;
            if (nan && bits[1] >>> 31 === (i & 2 ? 1 : 0)) count++;
        } else if (x === 0 && bits[1] === (i & 2 ? 0x80000000 : 0)) {
            count += 1000;
        }
    }
    return count;
}

class Box {
    constructor(value) { this.value = value; }
    read() { return this.value; }
}

export function changingFields(n) {
    const child = new Box(3);
    const outer = new Box(child);
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if (i === n >> 2) outer.value = undefined;
        if (i === n >> 1) outer.value = null;
        if (i === n - (n >> 2)) outer.value = child;
        const v = outer.read();
        sum += v === undefined ? 7 : v === null ? 11 : v.read();
    }
    return sum;
}

function recur(level, shared, flag) {
    const marker = flag ? shared : null;
    if (level === 0) return shared.read();
    const left = recur(level - 1, shared, flag);
    const extra = marker === null ? 5 : marker.read();
    return left + extra + recur(level - 1, shared, flag);
}

export function parentValues(n) {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += recur(4, new Box(i), i & 1);
    return sum;
}

// A nested leaf rewrites its caller's link through an alias. A later load of
// that slot must not reuse the former child, even if their classes are identical.
class Branch {
    constructor(value, left, right) {
        this.value = value;
        this.left = left;
        this.right = right;
    }
    sum(parent, substitute) {
        if (this.left === null) {
            if (this.value < 0) parent.left = substitute;
            return this.value;
        }
        const a = this.left.sum(this, substitute);
        const b = this.right.sum(this, substitute);
        return a + b + this.left.value;
    }
}

export function rewrittenChild(n) {
    const first = new Branch(-1, null, null), second = new Branch(42, null, null);
    const inner = new Branch(10, first, new Branch(2, null, null));
    const root = new Branch(8, inner, inner);
    let sum = 0;
    for (let i = 0; i < n; i++) {
        inner.left = first;
        sum += root.sum(null, second);
    }
    return sum;
}

const text = "hello, world";
const wide = "h\u00e9llo\u0101";
const codes = [104, 233, 108, 108, 111, 257];

export function leaves(n) {
    const stack = [];
    let good = 0;
    for (let i = 0; i < n; i++) {
        const k = i % 12;
        const length = stack.push(text.charCodeAt(k));
        const code = wide.charCodeAt(i % 6);
        const top = stack.pop();
        if (length === 1 && top === text.charCodeAt(k) && code === codes[i % 6]
            && Math.floor(i / 4) === (i >> 2) && Math.ceil(i / 4) === ((i + 3) >> 2)
            && Math.trunc((i + 5) / 4) === ((i + 5) >> 2)
            && Math.max(i / 2, 1.5) === (i < 3 ? 1.5 : i / 2)) {
            good++;
        }
    }
    return good;
}

export function powerOfTwoRemainders(n) {
    const divisor = 2 ** 31;
    let good = 0;
    for (let i = 0; i < n; i++) {
        const multiple = divisor * (i + 1);
        const positive = (multiple + 0.25) % divisor;
        const negative = -multiple % divisor;
        if (positive === 0.25 && negative === 0 && 1 / negative < 0) {
            good++;
        }
    }
    return good;
}

export function integerRemainders(n) {
    const divisor = 10 ** 12;
    let good = 0;
    for (let i = 0; i < n; i++) {
        const dividend = divisor * (i + 1) + i;
        if (dividend % divisor === i) {
            good++;
        }
    }
    return good;
}

class MethodOwner {
    static exact(value) { return value; }
    static forwarded(value) { return this.exact(value); }
}

export function classMethods(n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        total += MethodOwner.forwarded(i);
    }
    return total;
}

export function replaceClassMethod() {
    MethodOwner.exact = value => value + 1;
    return 0;
}
