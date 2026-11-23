const N = 4;

function main() {
    const den = 3n ** 210000n;
    const num = 7n ** 236000n;
    let s = 0n;
    for (let i = 0n; i < N; i++) {
        s += (num + i * den) / den;
    }
    console.log(`${s.toString(2).length} ${s % 1000003n}`);
}

main();
