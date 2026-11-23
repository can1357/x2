const N = 4000000;

function main() {
    let x = 0.0;
    let y = 1.0;
    for (let i = 0; i < N; i++) {
        x = x * 0.999 + y / 3.0;
        y = y + 0.5;
    }
    console.log(x.toFixed(6));
}

main();
