// RUN: --jit=off --baseline=off --gc-verify %s gc-workload
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT: function_prototype.out

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

function check(cond, label) { if (!cond) throw new Error(label); }
function Packet(x) { this.x = x; }
const key = "proto" + "type";
const initial = Packet[key];
Packet.prototype.read = function () { return this.x + 1; };
check(initial === Packet.prototype && Object.hasOwn(Packet, key), "stable own prototype");
function make(Ctor, x) { return new Ctor(x); }
const first = make(Packet, 10);
let sum = 0;
for (let i = 0; i < 32; ++i) sum += make(Packet, i).read();
check(sum === 528 && first instanceof Packet, "new uses the lazily installed prototype");

const replacement = { read() { return this.x + 100; } };
Packet.prototype = replacement;
const next = make(Packet, 10);
check(Packet[key] === replacement && next.read() === 110 && next instanceof Packet,
    "future construction uses the live replacement");
check(first.read() === 11 && !(first instanceof Packet), "old instances keep their prototype");

const overridden = function () {};
Object.defineProperty(overridden, key, { value: replacement });
check(overridden.prototype === replacement, "preexisting prototype value wins");
overridden.prototype = 42;
check(Object.getPrototypeOf(new overridden()) === Object.prototype && overridden.prototype === 42,
    "a primitive replacement is not rewritten");
const Other = function () {};
check(Other.prototype !== initial && Other.prototype === Other.prototype, "per-function identity");

const arrow = () => {};
const obj = { method() { return this; } };
async function asyncFunction() {}
function* generator() {}
check(arrow.prototype === undefined && obj.method.prototype === undefined &&
    asyncFunction.prototype === undefined && obj.method() === obj, "nonconstructor reads");
for (const f of [arrow, obj.method, asyncFunction, generator]) {
    let rejected = false;
    try { new f(); } catch (e) { rejected = e instanceof TypeError; }
    check(rejected, "nonconstructor new");
}
console.log("function prototype ok");
