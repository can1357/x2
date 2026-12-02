// Set/Map operations keyed by class instances loaded from an array, and lazily filled caches
// with holes read and written from the tail, in loops a trace compiles (jit_trace_shapes.rs
// checks the probes are inline and the holes are tested without a call).
class Node {
    constructor(id) { this.id = id; }
}
const nodes = Array.from({ length: 64 }, (_, i) => new Node(i));

function observe(observers, from) {
    let found = 0;
    for (let i = from; i < nodes.length; i++) {
        const node = nodes[i];
        observers.add(node);
        if (observers.has(node)) found++;
    }
    return found;
}

function lazyFill(n) {
    const blocks = [];
    let sum = 0;
    for (let i = n - 1; i >= 0; i--) {
        sum += blocks[i] ?? -1;
        blocks[i] = i;
        sum += blocks[i];
    }
    return sum;
}

// Map/Set lookups keyed by a string built afresh each time (a size cache keyed by a template
// literal): the table's hint names the entry, which the trace compares by content.
const caches = Array.from({ length: 64 }, () => new Map([["80x", 2]]));
const members = Array.from({ length: 64 }, () => new Set(["k80"]));
function paintLookup(width) {
    let sum = 0;
    for (let i = 0; i < caches.length; i++) {
        sum += caches[i].get(`${width}x`) ?? 0;
        if (members[i].has(`k${width}`)) sum++;
    }
    return sum;
}

let total = 0;
for (let round = 0; round < 20; round++) {
    total += paintLookup(80) - 64 * 3;
    const observers = new Set();
    total += observe(observers, 0) + observe(observers, 32);
    total += lazyFill(100);
    // A BigInt the same site has not seen is a key by value, not identity.
    const set = new Set([1n << 70n]);
    set.add(1n << 70n);
    total += set.size;
}
console.log(total === 20 * (64 + 32 + 4950 - 100 + 1) ? "identity keys ok" : `wrong ${total}`);
