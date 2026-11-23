const N = 4000000;

class P {
    constructor() {
        this.x = 0;
        this.y = 1;
    }
}

function main() {
    const p = new P();
    for (let i = 0; i < N; i++) {
        p.x += p.y;
    }
    console.log(p.x);
}

main();
