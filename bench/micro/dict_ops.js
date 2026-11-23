const N = 2000000;

function main() {
    const d = new Map();
    for (let i = 0; i < N; i++) {
        const k = i % 1000;
        d.set(k, (d.get(k) ?? 0) + 1);
    }
    console.log(d.size, d.get(7));
}

main();
