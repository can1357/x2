// A method reading four private fields of each of many instances of one class.
const N = 600;

class Node {
    #a;
    #b;
    #c;
    #d;

    constructor(i) {
        this.#a = i;
        this.#b = i & 15;
        this.#c = 3;
        this.#d = i % 7;
    }

    weight() {
        return this.#a + this.#b * this.#c - this.#d;
    }
}

function main() {
    const nodes = [];
    for (let i = 0; i < 5000; i++) nodes.push(new Node(i));
    let sum = 0;
    for (let round = 0; round < N; round++) {
        for (const node of nodes) sum += node.weight();
    }
    console.log(sum);
}

main();
