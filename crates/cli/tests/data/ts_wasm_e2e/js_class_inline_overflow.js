// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=off --baseline=off %s gc-workload

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

const first = Symbol("first"), second = Symbol("second");
class Box {
    constructor() { this.x = 1; this.y = 2; }
    method() { return 7; }
}
function read(o) { return o.method(); }
const a = new Box(), b = new Box();
let sum = 0;
for (let i = 0; i < 100; i++) sum += read(a);
a[first] = 3;
a.extra = 4;
a[second] = 5;
a.x = 6;
delete a.y;
a.y = 8;
a.method = function() { return 9; };
// STDOUT: 700 9 7 6 3 5
console.log(sum, read(a), read(b), a.x, a[first], a[second]);
// STDOUT: ["x","extra","y","method","Symbol(first)","Symbol(second)"]
console.log(JSON.stringify(Reflect.ownKeys(a).map(String)));
delete a.method;
// STDOUT: 7 ["x","extra","y"]
console.log(read(a), JSON.stringify(Object.keys(a)));
class Dynamic {}
const d = new Dynamic();
d[first] = 1;
d.name = 2;
d[second] = 3;
delete d[first];
d[first] = 4;
// STDOUT: 4 3 ["name","Symbol(second)","Symbol(first)"]
console.log(d[first], d[second], JSON.stringify(Reflect.ownKeys(d).map(String)));
class Inline { method() { return 11; } }
const inline = new Inline();
for (let i = 0; i < 100; i++) read(inline);
inline.method = function() { return 12; };
// STDOUT: 12
console.log(read(inline));
delete inline.method;
// STDOUT: 11
console.log(read(inline));
