// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 63 599 true false
// STDOUT: 9223372036854776157 349 1
// STDOUT: 300 true -721

function step(x) {
    return ((3n * -(-x) + 11n) % (2n ** 8n)) ^ 7n;
}
function words() {
    const set = new Set();
    const map = new Map();
    let x = 63n;
    for (let i = 0; i < 600; i++) {
        x = step(x);
        map.set(x, i);
        set.add(x);
    }
    return `${x} ${map.get(x + 0n)} ${set.has(x + 0n)} ${set.has(Number(x))}`;
}
function overflow() {
    let x = 9223372036854775507n;
    let greater = 0;
    let equal = 0;
    for (let i = 0; i < 650; i++) {
        x = x + 1n;
        if (x > 9223372036854775808 && !(x >= NaN)) greater++;
        if (x == 9223372036854775808) equal++;
    }
    return `${x} ${greater} ${equal}`;
}
function divide() {
    let x = -613n;
    let i = 0;
    try {
        for (; i < 400; i++) {
            const d = i < 300 ? 7n : 0n;
            x = x / d + x % d - 613n;
        }
    } catch (e) {
        return `${i} ${e instanceof RangeError} ${x}`;
    }
    return 'no error';
}
function signedRemainders() {
    const min = -(2n ** 63n);
    const divisors = [8n, -8n, min, 1n, -1n, 7n];
    for (let i = 0; i < 1800; ++i) {
        const d = divisors[Math.floor(i / 300)];
        const x = i % 3 === 0 ? min : BigInt(i % 2 ? -i : i);
        if (x % d !== x - (x / d) * d) throw new Error("bad signed remainder");
    }
}
// Change the operand signs, then the product width and the divisor class after warmup.
function productRemainders() {
    let modulus = (1n << 256n) - (1n << 44n) + 59n;
    for (let i = 0; i < 800; ++i) {
        const m = i >= 650 ? 1n << 1400n : modulus;
        const x = i % 2 ? m - 7n : 7n - m;
        const y = m + 11n;
        const r = x * y % m;
        if (r !== (i % 2 ? m - 77n : 77n - m)) throw new Error("bad product remainder");
        // Same-width addition/subtraction can either carry or cancel down to i128.
        const sum = x + y, diff = y - x;
        if (sum !== (i % 2 ? (m << 1n) + 4n : 18n) ||
            diff !== (i % 2 ? 18n : (m << 1n) + 4n)) throw new Error("bad signed sum");
        const scale = -(1n << 63n);
        if (x * scale !== -(x << 63n) || scale * y !== -(y << 63n)) throw new Error("bad scaled magnitude");
    }
    for (let i = 0; i <= 500; ++i) {
        const x = (1n << 180n) - 1n;
        if (i === 500) modulus = 0n;
        try {
            const r = x * x % modulus;
            if (i === 500 || r < 0n) throw new Error("missing RangeError");
        } catch (e) {
            if (i !== 500 || !(e instanceof RangeError)) throw e;
        }
    }
}
// A square escaping the arithmetic expression must stay a JS BigInt in every
// representation. Changing a nonliteral exponent must still use that exponent.
function squares() {
    const values = [0n, -11n, -(1n << 62n), 1n << 124n, (1n << 255n) - 11n,
                    -((1n << 260n) + 3n), (1n << 1500n) - 11n];
    for (let i = 0; i < 800; i++) {
        const x = values[i % values.length];
        const y = x ** 2n;
        if (typeof y !== 'bigint' || y !== x * x) throw new Error('bad square');
        const e = i < 600 ? 2n : 3n;
        if (x ** e !== (e === 2n ? y : y * x)) throw new Error('bad dynamic power');
    }
}
squares();
productRemainders();
signedRemainders();
console.log(words());
console.log(overflow());
console.log(divide());
