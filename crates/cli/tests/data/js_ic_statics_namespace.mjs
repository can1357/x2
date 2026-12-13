// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --deopt-stress %s
// STDOUT-FILE: js_ic_statics_namespace.out
// Cached loads of a function's own properties (`Foo.create()`) and of a module namespace's
// members (`ns.f()`), warm and then invalidated: rebinding, deleting, redefining as an
// accessor, a storage that already holds an accessor, live bindings, aliases and re-exports;
// and the pool Buffer.from and Buffer.concat slice small buffers from. The output is node's.
import * as ns from "./js_ic_member_helper.mjs";

const run = (label, body, rounds = 300) => {
    const seen = new Set();
    for (let i = 0; i < rounds; i++) {
        try {
            seen.add(JSON.stringify(body(i)));
        } catch (error) {
            seen.add(`${error.name}: ${error.message}`);
        }
    }
    console.log(label, [...seen].join(" | "));
};

function Foo() {}
Foo.create = (x) => x + 1;
run("static call", (i) => Foo.create(i % 3));
run("static rebind", (i) => {
    if (i === 150) Foo.create = (x) => -x;
    return Foo.create(1);
});
run("static delete", (i) => {
    if (i === 150) delete Foo.create;
    return typeof Foo.create;
});
function Bar() {}
Bar.make = () => "data";
run("static to accessor", (i) => {
    if (i === 150) Object.defineProperty(Bar, "make", { get: () => () => "getter", configurable: true });
    return Bar.make();
});
function Baz() {}
Object.defineProperty(Baz, Symbol.species, { get: () => Baz, configurable: true });
Baz.kind = () => "species storage";
run("accessor storage", (i) => {
    if (i === 150) Baz.kind = () => "rebound";
    return Baz.kind();
});
function Qux() {}
Object.setPrototypeOf(Qux, Uint8Array);
Qux.own = () => "own";
run("own over inherited", (i) => {
    if (i === 150) delete Qux.own;
    return typeof Qux.own === "function" ? Qux.own() : typeof Qux.from;
});
run("static this", (i) => {
    Foo.self = function () {
        return this === Foo;
    };
    return Foo.self();
});

run("namespace call", (i) => ns.plus(i % 2));
run("namespace live", (i) => {
    ns.bump();
    return ns.counter > 0;
});
run("namespace alias", (i) => ns.doubled(i % 2));
run("namespace reexport", (i) => ns.minus(i % 2));
run("namespace const", () => ns.table.a);
run("namespace missing", () => typeof ns.nothing);
console.log("final counter", ns.counter);

const { Buffer } = await import("node:buffer");
const small = Buffer.from("x".repeat(20));
const pooled = Buffer.from("y".repeat(40));
const next = Buffer.from("z".repeat(40));
console.log("pooled", pooled.buffer.byteLength > pooled.length, pooled.toString().length, next.toString()[0]);
console.log("pool shared", pooled.buffer === next.buffer, next.byteOffset - pooled.byteOffset >= 40);
console.log("pool aligned", next.byteOffset % 8 === 0);
const joined = Buffer.concat([pooled, next]);
console.log("concat", joined.length, joined.buffer.byteLength > joined.length, joined.toString("latin1", 38, 42));
const large = Buffer.from("w".repeat(40000));
console.log("large", large.buffer.byteLength, large.byteOffset);
console.log("small", small.toString(), small.length);
next.fill(0x61);
console.log("slices independent", pooled.toString()[39], next.toString()[0]);
