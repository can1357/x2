// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: node_buffer_empty.out
// Empty and zero-length buffers through Buffer's natives and what is built on them
// (toString in every encoding, concat, StringDecoder, TextEncoder, spawnSync with an
// encoding), called as methods, through `call`, and in a hot loop; the expected output is
// node's.
"use strict";
const { Buffer } = require("node:buffer");
const { StringDecoder } = require("node:string_decoder");
const { spawnSync } = require("node:child_process");

const show = (label, value) => console.log(label, JSON.stringify(value));
const attempt = (label, run) => {
    try {
        show(label, run());
    } catch (error) {
        console.log(label, "throws", error.name, error.code, error.message);
    }
};

const encodings = [undefined, "utf8", "utf-8", "UTF8", "hex", "base64", "base64url", "latin1", "binary", "ascii",
    "ucs2", "utf16le"];
const empties = {
    "concat([])": () => Buffer.concat([]),
    "concat([empty, empty])": () => Buffer.concat([Buffer.alloc(0), Buffer.from("")]),
    "concat([], 0)": () => Buffer.concat([], 0),
    "concat([ab], 0)": () => Buffer.concat([Buffer.from("ab")], 0),
    "alloc(0)": () => Buffer.alloc(0),
    "allocUnsafe(0)": () => Buffer.allocUnsafe(0),
    "from('')": () => Buffer.from(""),
    "from([])": () => Buffer.from([]),
    "subarray(1, 1)": () => Buffer.from("ab").subarray(1, 1),
};
for (const name in empties) {
    const make = empties[name];
    attempt(`${name} length`, () => make().length);
    for (const encoding of encodings) {
        attempt(`${name}.toString(${encoding})`, () => make().toString(encoding));
    }
    attempt(`${name}.toString(utf8, 0, 0)`, () => make().toString("utf8", 0, 0));
    attempt(`${name}.toString(utf8, 1)`, () => make().toString("utf8", 1));
    attempt(`${name}.toJSON()`, () => make().toJSON());
    attempt(`${name}.equals(empty)`, () => make().equals(Buffer.alloc(0)));
    attempt(`${name}.compare(ab)`, () => make().compare(Buffer.from("ab")));
    attempt(`${name}.indexOf(a)`, () => make().indexOf("a"));
    attempt(`${name}.includes('')`, () => make().includes(""));
    attempt(`${name}.fill(1)`, () => make().fill(1).length);
    attempt(`${name}.write(x)`, () => make().write("x"));
    attempt(`${name}.readUInt8()`, () => make().readUInt8());
    attempt(`${name}.swap16()`, () => make().swap16().length);
    attempt(`String(${name})`, () => String(make()));
    attempt(`${name} + ''`, () => `${make()}`);
}

// The prototype's natives receive the receiver as `this` however they are called.
const ab = Buffer.from("ab");
attempt("toString.call(ab)", () => Buffer.prototype.toString.call(ab));
attempt("toString.call(Uint8Array)", () => Buffer.prototype.toString.call(new Uint8Array([65, 66]), "hex"));
attempt("toString.apply(ab)", () => Buffer.prototype.toString.apply(ab, ["base64"]));
attempt("readUInt8.call(ab, 1)", () => Buffer.prototype.readUInt8.call(ab, 1));
attempt("readUint16LE.call(ab)", () => Buffer.prototype.readUint16LE.call(ab));
attempt("equals.call(ab, ab)", () => Buffer.prototype.equals.call(ab, Buffer.from("ab")));
attempt("write.call(empty)", () => Buffer.prototype.write.call(Buffer.alloc(2), "hi"));
const { toString } = Buffer.prototype;
attempt("bound toString", () => toString.bind(Buffer.from("xy"))("hex"));

// A hot loop over empty and short buffers in every encoding.
let total = 0;
for (let i = 0; i < 2000; i++) {
    const buf = i % 3 === 0 ? Buffer.concat([]) : Buffer.from(i % 3 === 1 ? "" : "z");
    total += buf.toString(encodings[i % encodings.length]).length;
    total += Buffer.concat([buf, buf]).toString("utf8").length;
}
show("hot loop", total);

// StringDecoder ends with nothing written, after empty writes and after a split character.
for (const encoding of ["utf8", "utf16le", "base64", "hex", "latin1"]) {
    const decoder = new StringDecoder(encoding);
    attempt(`StringDecoder(${encoding}).end()`, () => decoder.end());
    const again = new StringDecoder(encoding);
    attempt(`StringDecoder(${encoding}).write(empty)`, () => again.write(Buffer.alloc(0)));
    attempt(`StringDecoder(${encoding}).end(empty)`, () => again.end(Buffer.concat([])));
}
const split = new StringDecoder("utf8");
attempt("split write", () => split.write(Buffer.from([0xe2, 0x82])));
attempt("split end", () => split.end());

// TextEncoder and TextDecoder on empty input.
const encoder = new TextEncoder();
attempt("TextEncoder encode()", () => Array.from(encoder.encode()));
attempt("TextEncoder encode('')", () => Array.from(encoder.encode("")));
attempt("TextEncoder encode('ab')", () => Array.from(encoder.encode("ab")));
attempt("TextDecoder decode(empty)", () => new TextDecoder().decode(Buffer.concat([])));

// A child's empty and non-empty output decoded through `encoding`.
attempt("spawnSync empty", () => {
    const result = spawnSync("sh", ["-c", "true"], { encoding: "utf8" });
    return [result.status, result.stdout, result.stderr];
});
attempt("spawnSync output", () => {
    const result = spawnSync("sh", ["-c", "printf hi; printf oops >&2"], { encoding: "utf8" });
    return [result.status, result.stdout, result.stderr];
});
attempt("spawnSync buffer", () => {
    const result = spawnSync("sh", ["-c", "true"]);
    return [Buffer.isBuffer(result.stdout), result.stdout.length];
});
