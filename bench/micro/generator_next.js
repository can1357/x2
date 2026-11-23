const N = 400000;

function* lcg(seed) {
    while (true) {
        // Python's (1103515245 * seed + 12345) % 2147483648, exact in 32-bit arithmetic.
        seed = (Math.imul(1103515245, seed) + 12345) & 0x7fffffff;
        yield seed;
    }
}

function main() {
    const rng0 = lcg(0);
    const rng1 = lcg(1);
    let s = 0;
    for (let i = 0; i < N; i++) {
        s += rng0.next().value % 1000 - rng1.next().value % 1000;
    }
    console.log(s);
}

main();
