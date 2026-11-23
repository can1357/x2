const N = 3000000;

class C {
    constructor() {
        this.n = 0;
    }

    add(k) {
        this.n += k;
    }
}

function main() {
    const c = new C();
    for (let i = 0; i < N; i++) {
        c.add(i);
    }
    console.log(c.n);
}

main();
