// RUN: %tiers %s
// STDOUT-FILE: js_open_class_method_cache.out
// A method load site that cached a native prototype method of an open class (EventEmitter's
// emit/on/listenerCount) follows own shadowing, prototype replacement and a change of the prototype chain.
const { EventEmitter } = require("node:events");

function run(emitter) {
    let total = 0;
    for (let i = 0; i < 200; i++) total += emitter.emit("x", i) ? 1 : 0;
    return total;
}

const a = new EventEmitter();
let sum = 0;
a.on("x", (value) => { sum += value; });
console.log(run(a), sum);

// An own property shadows the cached prototype method.
const b = new EventEmitter();
b.emit = function (type, value) { sum -= value; return false; };
console.log(run(b), sum);
delete b.emit;
b.on("x", () => {});
console.log(run(b), sum);

// A subclass's own method, and an instance of the base again at the same site.
class Loud extends EventEmitter {
    emit(type, value) { return super.emit(type, value * 2); }
}
const c = new Loud();
c.on("x", (value) => { sum += value; });
console.log(run(c), sum, run(a), sum);

// Replacing the prototype's method, then restoring it.
const original = EventEmitter.prototype.emit;
EventEmitter.prototype.emit = function () { return false; };
console.log(run(a), sum);
EventEmitter.prototype.emit = original;
console.log(run(a), sum);

// A class whose prototype's parent changes after the site cached the inherited method.
class Quiet extends EventEmitter {}
const d = new Quiet();
d.on("x", () => {});
console.log(run(d));
Object.setPrototypeOf(Quiet.prototype, { emit() { return false; } });
console.log(run(d));

// Other native methods through cached loads.
let count = 0;
for (let i = 0; i < 200; i++) count += a.listenerCount("x");
console.log(count, typeof a.on, a.on === EventEmitter.prototype.on);
