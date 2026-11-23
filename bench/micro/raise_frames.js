const N = 200000;

function d(i) {
    const x = i * 2;
    throw new RangeError(x);
}

function c(i) {
    const y = i + 1;
    return d(i);
}

function b(i) {
    const z = i - 1;
    return c(i);
}

function a(i) {
    const w = i;
    return b(i);
}

function main() {
    let n = 0;
    for (let i = 0; i < N; i++) {
        try {
            a(i);
        } catch (e) {
            if (!(e instanceof RangeError)) {
                throw e;
            }
            n += 1;
        }
    }
    console.log(n);
}

main();
