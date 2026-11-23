export function literalShapes(n) {
    let previous = {x: 0, y: null, a: 0, b: 0, z: 0};
    let total = 0;
    for (let i = 0; i < n; i++) {
        const node = {x: i, y: previous, a: 2, b: 3, z: i};
        previous.x = 1;
        total += node.x + node.y.x + node.a + node.b + node.z;
        previous = node;
    }
    return total;
}

export function literalExit(n) {
    for (let i = 0; i < n; i++) {
        const child = {x: i};
        const pair = {left: child, right: child};
        if (i === n - 1) {
            return pair;
        }
    }
    return null;
}

export function incrementalShapes(n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const node = {};
        node.x = i;
        node.y = i + 1;
        total += node.x + node.y;
    }
    return total;
}
