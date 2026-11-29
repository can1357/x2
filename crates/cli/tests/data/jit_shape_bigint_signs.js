// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// Comparisons of BigInts with zero and their truth, across every representation (an inline
// word, an inline i128, inline limbs, an arbitrary-precision payload) and changes between
// them inside one trace; two's-complement bitwise operators and shifts on multi-limb values.
const values = [
    0n, 5n, -5n, 2n ** 100n, -(2n ** 100n), 2n ** 200n + 3n, -(2n ** 200n) - 3n,
    2n ** 2000n, -(2n ** 2000n), 2n ** 127n, -(2n ** 127n), 1n,
];

function signs() {
    const counts = new Array(14).fill(0);
    for (let i = 0; i < 3000; i++) {
        const x = values[(i * 7) % values.length];
        if (x > 0) counts[0]++;
        if (x >= 0n) counts[1]++;
        if (x < 0n) counts[2]++;
        if (x <= 0) counts[3]++;
        if (x == 0) counts[4]++;
        if (x != 0n) counts[5]++;
        if (x === 0n) counts[6]++;
        if (x !== 0n) counts[7]++;
        if (x === 0) counts[8]++;
        if (0 < x) counts[9]++;
        if (0n >= x) counts[10]++;
        if (x) counts[11]++;
        if (!x) counts[12]++;
        if (x > -0) counts[13]++;
    }
    return counts.join(" ");
}

function bits() {
    let acc = 0n;
    const big = [
        (2n ** 64n) * 0x1234_5678n - 1n, -(2n ** 64n), -(2n ** 128n), 2n ** 192n - 1n,
        -(2n ** 300n) + 12345n, 3n ** 150n, -(3n ** 150n), 2n ** 1100n - 7n, -(2n ** 1100n),
        -1n, 0n, 9n,
    ];
    for (let i = 0; i < 400; i++) {
        const a = big[i % big.length];
        const b = big[(i * 5 + 3) % big.length];
        const s = BigInt((i * 13) % 200);
        const r = (a & b) ^ ((a | b) >> 3n) ^ (a ^ b) ^ (a << s) ^ (b >> s) ^ (a >> 130n);
        acc = (acc * 1000003n + r) % (2n ** 127n - 1n);
    }
    return acc.toString(16);
}

// STDOUT: 1500 1750 1250 1500 250 2750 250 2750 0 1500 1500 2750 250 1500
console.log(signs());
// STDOUT: -52b445fe70870d4e7baa85d6d41c72eb
console.log(bits());
