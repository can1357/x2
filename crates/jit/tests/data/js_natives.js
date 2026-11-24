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
    const raw = new Uint8Array(16);
    const floats = new Float64Array(raw.buffer);
    // A signalling NaN payload (0x7ff0000000000001) and +0.
    raw[0] = 1;
    raw[6] = 0xf0;
    raw[7] = 0x7f;
    let count = 0;
    for (let i = 0; i < n; i++) {
        const x = floats[i & 1];
        if (x !== x) count++;
        else if (x === 0) count += 1000;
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
