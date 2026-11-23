const N = 1000;

async function* numbers() {
    let i = 2;
    while (true) {
        yield i;
        i += 1;
    }
}

async function* sieve(source, prime) {
    for await (const i of source) {
        if (i % prime) {
            yield i;
        }
    }
}

async function primes(n) {
    let source = numbers();
    let total = 0;
    for (let k = 0; k < n; k++) {
        const prime = (await source.next()).value;
        total += prime;
        source = sieve(source, prime);
    }
    return total;
}

function main() {
    primes(N).then((total) => console.log(total));
}

main();
