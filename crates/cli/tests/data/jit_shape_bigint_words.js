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
console.log(words());
console.log(overflow());
console.log(divide());
