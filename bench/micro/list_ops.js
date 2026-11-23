const N = 3000000;

function main() {
    let s = 0;
    for (let k = 0; k < N / 1000; k++) {
        const a = [];
        for (let i = 0; i < 1000; i++) {
            a.push(i);
        }
        for (let i = 0; i < a.length; i++) {
            s += a[i];
        }
    }
    console.log(s);
}

main();
