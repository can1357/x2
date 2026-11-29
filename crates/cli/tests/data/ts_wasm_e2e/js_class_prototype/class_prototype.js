// RUN: --jit=off --baseline=off --gc-verify %s gc-workload
// RUN: --jit=on --baseline=off --jit-hotloop=4 --gc-verify %s
// RUN: --jit=off --baseline=always %s
// STDOUT: class_prototype.out

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

import { Foreign } from "./foreign";
class Counter {
    constructor(x) { this.x = x; }
    step(v) { return this.x + v; }
    static label() { return "counter"; }
    #privateMethod() { return 100; }
}
class Derived extends Counter {}
class Hooked extends Foreign {}
function twice(v) { return this.x + 2 * v; }
function own(v) { return this.x - v; }
function hotClassPrototype(n) {
    const a = new Counter(40);
    const b = new Derived(60);
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        if (i === 64) a.step = own;
        if (i === 128) Counter.prototype.step = twice;
        sum += a.step(i & 7) + b.step(i & 7);
    }
    return sum + ":" + a.step(7) + ":" + b.step(7);
}
const p = Counter.prototype;
check(p !== Counter && p === Counter["prototype"] && p.constructor === Counter, "owner");
const instance = new Counter(1);
check(Object.getPrototypeOf(instance) === p && instance.constructor === Counter, "instance prototype");
check(Object.getPrototypeOf(Derived.prototype) === p, "derived prototype");
check(Object.getPrototypeOf(Derived) === Counter, "derived constructor");
check(p["#privateMethod"] === undefined && p.label === undefined && Counter.step === undefined, "private and static members");
check(hotClassPrototype(256) === "26496:33:74", "method invalidation and own receiver");
p.x = 10;
check(p.step(2) === 14 && new Derived(2).step(3) === 8, "prototype receiver");
p["label"] = (v) => v + 1;
check(Counter.label() === "counter" && new Counter(0).label(5) === 6, "static collision");
delete p.label;
check(p.label === undefined && Counter.label() === "counter", "prototype deletion");
class Access {
    get total() { return this.storage + 1; }
    set total(next) { this.storage = next; }
}
Access.prototype.total = 15;
check(Access.prototype.total === 16 && new Access().total === 16, "prototype accessors");
function detach() { return (class Detached {}).prototype; }
const detached = detach();
check(detached.constructor.prototype === detached, "prototype keeps its owner alive");
check(Hooked.prototype === 41 && Foreign.prototype === 41, "metaclass descriptor get");
Hooked.prototype = 42;
check(Hooked.prototype === 42 && Foreign.prototype === 41, "metaclass descriptor set");
console.log("class prototypes ok");
