// A method with a loop of its own and an entry trace whose taken path is long (many
// instructions before it returns, past the recorder's budget for such callees): called from a
// hot loop, it is linked to its entry trace (a stitch trace resumes after the call) rather than
// inlined, which would grow every trace that calls it. jit_trace_shapes.rs checks the stitch.
class Cell {
    constructor(id) { this.id = id; this.parts = [id, id + 1]; this.done = true; }
    render() {
        let a = this.id, b = a + 1, c = a + 2, d = a + 3;
        a = (a * 3 + b) | 0; b = (b * 5 + c) | 0; c = (c * 7 + d) | 0; d = (d * 11 + a) | 0;
        a = (a ^ b) + (c & d); b = (b ^ c) + (d & a); c = (c ^ d) + (a & b); d = (d ^ a) + (b & c);
        a = (a * 3 + b) | 0; b = (b * 5 + c) | 0; c = (c * 7 + d) | 0; d = (d * 11 + a) | 0;
        a = (a ^ b) + (c & d); b = (b ^ c) + (d & a); c = (c ^ d) + (a & b); d = (d ^ a) + (b & c);
        a = (a * 3 + b) | 0; b = (b * 5 + c) | 0; c = (c * 7 + d) | 0; d = (d * 11 + a) | 0;
        const sum = (a + b + c + d) & 1023;
        if (this.done) return sum;
        let total = sum;
        for (const part of this.parts) total += part;
        return total;
    }
}
const cells = Array.from({ length: 16 }, (_, i) => new Cell(i));
for (let k = 0; k < 18; k++) for (const cell of cells) { cell.done = false; cell.render(); cell.done = true; }
function sweep() {
    let sum = 0;
    for (let i = 0; i < cells.length; i++) sum += cells[i].render();
    return sum;
}
let total = 0;
for (let round = 0; round < 400; round++) total += sweep();
const want = 400 * cells.reduce((s, cell) => s + cell.render(), 0);
console.log(total === want ? "loop callee budget ok" : `wrong ${total} ${want}`);
