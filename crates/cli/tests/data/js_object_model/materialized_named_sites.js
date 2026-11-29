// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: 255 19 99 17 11
// STDOUT: 71 31 19
// STDOUT: undefined 23
// STDOUT: 42
// STDOUT: inherited,target
const tag = Symbol("private");
function row(first, value) {
    const o = {};
    for (let i = 0; i < 12; i++) o["field" + i] = i;
    if (first) o.a = 99;
    o.target = value;
    if (!first) o.a = 99;
    Object.defineProperty(o, tag, {value: 11});
    return o;
}
function read(o) { return o.target; }
function missing(o) { return o.optional; }
function write(o, n) { o.target = n; }
const a = row(true, 1), b = row(false, 2);
for (let i = 0; i < 256; i++) {
    const item = i % 2 ? a : b;
    write(item, i); if (read(item) !== i || missing(item) !== undefined) throw Error("wrong entry");
}
for (const value of [null, undefined, "moved", false, 3.5]) {
    write(b, value);
    if (read(b) !== value || read(a) !== 255) throw Error("wrong live value");
}
delete b.target; b.other = 17; b.target = 19;
console.log(read(a), read(b), b.a, b.other, b[tag]);
Object.defineProperty(a, "target", {get(){return 71}, set(n){this.saved = n}, configurable:true});
write(a, 31); console.log(read(a), a.saved, read(b));
Object.setPrototypeOf(b, {optional: 23}); console.log(missing(a), missing(b));
Object.defineProperty(b, "target", {value: 42, writable: false});
try { write(b, 12); } catch {}
console.log(read(b));
const error = {}, traps = [];
delete b.target;
Object.setPrototypeOf(b, { get target() { traps.push("inherited"); throw error; } });
const proxy = new Proxy(a, { get(o, k) { traps.push(k); throw error; } });
for (const receiver of [b, proxy]) {
    try { read(receiver); throw Error("expected an abrupt completion"); }
    catch (e) { if (e !== error) throw e; }
}
console.log(traps.join(","));
