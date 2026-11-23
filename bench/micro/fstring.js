const N = 1000000;

function main() {
    let t = 0;
    for (let i = 0; i < N; i++) {
        const s = `${i}:${String(i * 2).padStart(8)}|${i & 1 ? "x" : "y"}`;
        t += s.length;
    }
    console.log(t);
}

main();
