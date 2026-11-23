const N = 1000000;

function main() {
    let n = 0;
    for (let i = 0; i < N; i++) {
        try {
            if (i & 1) {
                throw new RangeError(i);
            }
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
