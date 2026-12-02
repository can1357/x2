// A method with a loop of its own that returns before it (a computed's `refresh` when clean),
// given an entry trace by cold calls, then called from a hot loop through another method:
// jit_trace_shapes.rs checks the loop's trace inlines it instead of linking into its entry
// trace and resuming in a stitch trace.
class Node {
    constructor(id) { this.id = id; this.clean = true; this.sources = [id]; this.value = id; }
    refresh() {
        if (this.clean) return;
        let sum = 0;
        for (const source of this.sources) sum += source;
        this.value = sum;
        this.clean = true;
    }
    read() {
        this.refresh();
        return this.value;
    }
}
const nodes = Array.from({ length: 16 }, (_, i) => new Node(i));
for (let k = 0; k < 18; k++) for (const node of nodes) { node.clean = false; node.refresh(); }
function sweep() {
    let sum = 0;
    for (let i = 0; i < nodes.length; i++) sum += nodes[i].read();
    return sum;
}
let total = 0;
for (let round = 0; round < 400; round++) total += sweep();
console.log(total === 400 * 120 ? "loop callee ok" : `wrong ${total}`);
