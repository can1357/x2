const N = 150;

function main() {
    const data = [];
    for (let i = 0; i < 10000; i++) {
        data.push((i * 7919) % 10007);
    }
    let t = 0;
    for (let k = 0; k < N; k++) {
        t += [...data].sort((a, b) => a - b)[5000] + Math.max(...data) + data.reduce((a, b) => a + b, 0);
    }
    console.log(t);
}

main();
