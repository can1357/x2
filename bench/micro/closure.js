const N = 3000000;

function make() {
    let n = 0;
    function inc() {
        n += 1;
        return n;
    }
    return inc;
}

function main() {
    const inc = make();
    for (let i = 0; i < N; i++) {
        inc();
    }
    console.log(inc());
}

main();
