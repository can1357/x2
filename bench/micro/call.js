const N = 4000000;

function f(x) {
    return x + 1;
}

function main() {
    let s = 0;
    for (let i = 0; i < N; i++) {
        s = f(s);
    }
    console.log(s);
}

main();
