const N = 6000000;

const K = 3;

function main() {
    let s = 0;
    for (let i = 0; i < N; i++) {
        s += K;
    }
    console.log(s);
}

main();
