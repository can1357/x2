// Reading properties that Object.defineProperty installed as getters on plain objects.
const N = 2000000;

function total() {
    return this.base + this.extra;
}

function item(i) {
    const object = { base: i, extra: i & 7 };
    Object.defineProperty(object, "total", { get: total, enumerable: true, configurable: true });
    return object;
}

function main() {
    const items = [];
    for (let i = 0; i < 64; i++) items.push(item(i));
    let sum = 0;
    for (let round = 0; round < N; round++) {
        sum += items[round & 63].total;
        sum += items[(round * 7) & 63].total;
    }
    console.log(sum);
}

main();
