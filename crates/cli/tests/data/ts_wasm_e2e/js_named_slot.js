// RUN: --baseline=off --jit-hotloop=4 --gc-verify %s
// RUN: --baseline=off --jit-hotloop=4 --gc-verify --deopt-stress %s
// STDOUT: js_named_slot.out

const tag = Symbol("tag");
const rows = [];
for (let i = 0; i < 128; i++) {
    const r = Object.assign({}, JSON.parse(`{"id":${i},"name":"item"}`));
    if (i % 3 === 0) r.extra = i;
    Object.defineProperty(r, tag, {value:i, configurable:true});
    rows.push(r);
}
function read() {
    let n = 0;
    for (let i = 0; i < rows.length; i++) n += rows[i].id + (rows[i].rank ?? 0);
    return n;
}
for (let j = 0; j < 40; j++) if (read() !== 8128) throw Error("warmup");
let called = 0;
Object.defineProperty(rows[42], "id", {get() { called++; return 100; }});
Object.setPrototypeOf(rows[43], {get rank() { called++; return 9; }});
delete rows[44].id;
rows[44].id = 2;
rows[45].rank = 3;
for (let j = 0; j < 40; j++) if (read() !== 8156) throw Error("slot");
if (called !== 80) throw Error(`getter count ${called}`);
console.log("named slots ok");
