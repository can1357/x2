// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=2 %s
// STDOUT: tree.out

import { reorder } from "./mutate";
function node(left, right) { return { left, right }; }
function total(nodes) {
    let sum = 0;
    for (let i = 0; i < 600; i++) sum += nodes[i % 3].left;
    return sum;
}
const a = node(1, 2);
const b = node(4, 8);
const c = { right: 16, left: 32 };
const nodes = [a, b, c];
console.log(total(nodes));
b.left = 10;
reorder(a);
console.log(total(nodes));
