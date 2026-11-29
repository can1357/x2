// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: native_listener_table.out
const emit = require("events").EventEmitter.prototype.emit;
let seen = "", reads = 0;
const table = id => ({ ping() { seen += id; } });
class A { pad = table("!"); _events = table("a"); }
class B { _events = table("c"); pad = table("!"); }
const a = new A(), sibling = new A();
const fire = receiver => emit.call(receiver, "ping");
fire(a);
a._events = table("b");
fire(a);
fire(new B());
Object.defineProperty(sibling, "_events", { get() { ++reads; return table("g"); } });
fire(a);
fire(sibling);
delete a._events;
A.prototype._events = table("p");
fire(a);
console.log(seen, reads);
