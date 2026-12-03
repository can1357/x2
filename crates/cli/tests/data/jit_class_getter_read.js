// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_class_getter_read.out
// Reads of a constructor's own accessor in traces: a native class's accessor whose getter
// is a declared leaf is one call of its body behind the class's identity and version; a JS
// getter stays a step with the class as `this`. The guards fail when another class reaches
// the site, the getter is replaced, the accessor becomes data or is deleted, the getter
// throws, a subclass reads the inherited accessor, and the native accessor's value changes.
"use strict";
const { EventEmitter } = require("node:events");
const out = [];
let calls = 0;
class Counter {
    static #base = 100;
    static get next() { calls++; return this.#base + calls; }
    static get label() { return `label:${this.name}`; }
}
class Other {
    static get next() { calls += 2; return -calls; }
    static get label() { return "other"; }
}
class Thrower {
    static limit = 1000;
    static get next() { if (++calls > this.limit) throw new RangeError(`past ${this.limit}`); return 1; }
    static get label() { return "thrower"; }
}
// The read sits two frames below the loop: the step runs with those frames real.
function read(C) { return C.next; }
function both(C) { return `${read(C)}:${C.label}`.length + read(C); }
function sum(C, n) {
    let total = 0;
    for (let i = 0; i < n; i++) total += both(C);
    return total;
}
out.push(`counter ${sum(Counter, 300)} ${calls}`);
out.push(`other ${sum(Other, 300)} ${calls}`);
out.push(`counter again ${sum(Counter, 300)} ${calls}`);
Object.defineProperty(Counter, "next", { get() { calls += 3; return 7; }, configurable: true });
out.push(`replaced ${sum(Counter, 300)} ${calls}`);
Object.defineProperty(Counter, "next", { value: 5, writable: true, configurable: true });
out.push(`data ${sum(Counter, 300)} ${calls}`);
delete Counter.next;
out.push(`deleted ${sum(Counter, 3)} ${calls}`);
Object.defineProperty(Counter, "next", { get: undefined, set(v) { calls = v; }, configurable: true });
out.push(`setter only ${sum(Counter, 300)} ${calls}`);
calls = 0;
out.push(`thrower ${sum(Thrower, 300)} ${calls}`);
Thrower.limit = 900;
try { sum(Thrower, 300); } catch (error) { out.push(`${error.constructor.name}: ${error.message} ${calls}`); }

// A native class's accessor: its value changes under the trace, a subclass reads the
// inherited accessor at the same site, and a rejected store leaves it alone.
function listeners(C, n, flip) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === flip) EventEmitter.defaultMaxListeners = 3;
        total += C.defaultMaxListeners;
    }
    return total;
}
class Sub extends EventEmitter {}
out.push(`native ${listeners(EventEmitter, 300, -1)} ${listeners(EventEmitter, 300, 150)}`);
EventEmitter.defaultMaxListeners = 10;
out.push(`subclass ${listeners(Sub, 300, -1)} ${listeners(EventEmitter, 300, -1)}`);
try { EventEmitter.defaultMaxListeners = -1; } catch (error) { out.push(error.code); }
out.push(`kept ${listeners(EventEmitter, 300, -1)}`);
const getter = Object.getOwnPropertyDescriptor(EventEmitter, "defaultMaxListeners").get;
out.push(`getter ${getter.call(EventEmitter)} ${getter.call(undefined)}`);
console.log(out.join("\n"));
