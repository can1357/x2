const N = 10000000;

function main() {
    let t = 0;
    for (let i = 0; i < N; i++) {
        t += Math.atan2(i, 7) + Math.log(i + 1);
    }
    console.log(t.toFixed(3));
}

main();
