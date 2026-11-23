const N = 80;

class Node {
    constructor(value, left, right) {
        this.value = value;
        this.left = left;
        this.right = right;
        this.hash = null;
    }

    calHash() {
        if (this.hash == null) {
            if (this.value != null) {
                this.hash = this.value;
            } else if (this.left != null && this.right != null) {
                this.hash = this.left.calHash() + this.right.calHash();
            }
        }
        return this.hash;
    }
}

function make(d) {
    if (d > 0) {
        return new Node(null, make(d - 1), make(d - 1));
    }
    return new Node(1, null, null);
}

function main() {
    let total = 0;
    for (let i = 0; i < N; i++) {
        total += make(12).calHash();
    }
    console.log(total);
}

main();
