export function literalShapes(n) {
    let previous = {x: 0, y: null};
    let total = 0;
    for (let i = 0; i < n; i++) {
        const node = {x: i, y: previous};
        previous.x = 1;
        total += node.x + node.y.x;
        previous = node;
    }
    return total;
}
