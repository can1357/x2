const N = 3000000;

function* gen(n) {
    for (let i = 0; i < n; i++) {
        yield i * i;
    }
}

function main() {
    let s = 0;
    for (const v of gen(N)) {
        s += v;
    }
    console.log(s);
}

main();
