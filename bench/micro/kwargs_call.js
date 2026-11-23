const N = 2000000;

// JavaScript's keyword arguments: an options object, destructured with defaults.
function f(a, { b = 2, c = 3 } = {}) {
    return a + b + c;
}

function main() {
    let s = 0;
    for (let i = 0; i < N; i++) {
        s += f(i, { c: 1 });
    }
    console.log(s);
}

main();
