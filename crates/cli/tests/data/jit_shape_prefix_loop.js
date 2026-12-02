// A loop entered at its step that indexes with the value it just tested against a limit equal
// to the arrays' length (`while (d < n && a[d] === b[d]) d++`): its trace runs every
// iteration, not exiting back to its own header on each one (and then retired as a trace whose
// exits keep returning to its anchor). jit_trace_shapes.rs checks the shape.
function prefix(a, b) {
    const n = Math.min(a.length, b.length);
    let d = 0;
    while (d < n && a[d] === b[d]) d++;
    return d;
}
const objs = Array.from({ length: 2000 }, (_, i) => ({ i }));
const copy = objs.slice();
let total = 0;
for (let r = 0; r < 80; r++) total += prefix(objs, copy);
console.log(total === 80 * 2000 ? "prefix ok" : `wrong ${total}`);
