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

export function dynamicFields(n) {
    const rows = [{left: 1, right: 2}, {left: 10, right: 20}];
    const keys = ["left", "right"];
    let reads = 0, total = 0;
    for (let i = 0; i < n; i++) {
        if (i === (n >> 1)) {
            rows[1] = {right: 100, left: 50};
            keys[0] = ["le", "ft"].join("");
        }
        if (i === n - 8) {
            Object.defineProperty(rows[0], "right", {
                get() { reads++; return this.left; },
                set(v) { this.left = v; }
            });
        }
        const row = rows[i & 1], key = keys[(i >> 1) & 1];
        const v = row[key] + 1;
        row[key] = v;
        total += v;
    }
    return total + 1000 * reads;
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
