const N = 8000;

function main() {
    const den = 3n ** 50000n;
    const rem = 7n ** 28000n;
    const nums = [];
    for (let q = 1n; q < 10n; q++) {
        nums.push(den * q + rem);
    }
    let s = 0n;
    for (let i = 0; i < N; i++) {
        s += nums[i % 9] / den;
    }
    console.log(`${s}`);
}

main();
