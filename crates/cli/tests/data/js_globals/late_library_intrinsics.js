// RUN: %tiers %s
// STDOUT: []
// STDOUT: true true true true
// Library modules that load on first use (`process`, `Buffer`, `node:events`, `EventTarget`,
// web streams, `util.inspect`) may load after a program replaced intrinsic functions; what
// they call while loading are the realm's own intrinsics (ADR 0215), as Node's primordials
// make them. Every replaceable intrinsic method is wrapped here, and the wrappers record each
// call made from library code while the modules load.
const calls = [];
const getOwn = Object.getOwnPropertyDescriptor, define = Object.defineProperty, ownKeys = Reflect.ownKeys;
const apply = Reflect.apply, construct = Reflect.construct, ErrorCtor = Error;
const test = RegExp.prototype.test, split = String.prototype.split, push = Array.prototype.push;
const library = /\((internal|node|bun):/;
const targets = [Object, Symbol, Reflect, Array, Number, String, JSON, Math, Promise, Object.prototype,
    Array.prototype, Function.prototype, String.prototype, Map.prototype, Set.prototype, Promise.prototype];
const restore = [];
let recording = false;
for (const target of targets) {
    for (const key of ownKeys(target)) {
        const descriptor = getOwn(target, key);
        if (!descriptor || typeof descriptor.value !== "function" || !descriptor.writable || key === "constructor") continue;
        const original = descriptor.value;
        const wrapper = function (...args) {
            if (recording) {
                recording = false;
                const caller = apply(split, new ErrorCtor().stack, ["\n"])[2] ?? "";
                if (apply(test, library, [caller])) apply(push, calls, [String(key.description ?? key)]);
                recording = true;
            }
            return new.target ? construct(original, args, new.target) : apply(original, this, args);
        };
        define(target, key, { ...descriptor, value: wrapper });
        apply(push, restore, [[target, key, descriptor]]);
    }
}
recording = true;
const modules = [];
for (const specifier of ["node:process", "node:buffer", "node:events", "internal:util/inspect",
    "internal:event-target", "internal:webstreams/readable"]) {
    apply(push, modules, [await import(specifier)]);
}
recording = false;
const results = [typeof process.argv[0], typeof Buffer.from("x")];
const { EventEmitter } = modules[2];
const stream = new modules[1].Blob(["x"]).stream();
for (const [target, key, descriptor] of restore) define(target, key, descriptor);
console.log(JSON.stringify(calls));
console.log(results[0] === "string", results[1] === "object", typeof EventEmitter === "function", (await stream.getReader().read()).value[0] === 120);
