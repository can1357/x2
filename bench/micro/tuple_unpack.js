const N = 4000000;

function main() {
    let a = 0;
    let b = 1;
    for (let i = 0; i < N; i++) {
        [a, b] = [b, (a + b) % 1000003];
    }
    console.log(a);
}

main();
