// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: node_buffer_methods.out
// Buffer's per-call surface (numeric accessors, search, compare, fill, copy, write, swaps,
// toJSON, the statics) on common and edge-case arguments; the expected output is node's.
"use strict";
const { Buffer } = require("node:buffer");

const show = (label, value) => console.log(label, typeof value === "bigint" ? `${value}n` : JSON.stringify(value));
const attempt = (label, run) => {
    try {
        show(label, run());
    } catch (error) {
        console.log(label, "throws", error.name, error.code, error.message);
    }
};

const b = Buffer.from([0x01, 0x82, 0xff, 0x7f, 0x80, 0x00, 0x10, 0xfe, 0x55, 0xaa, 0x33, 0x44]);
const reads = ["readUInt8", "readUInt16LE", "readUInt16BE", "readUInt32LE", "readUInt32BE", "readInt8", "readInt16LE",
    "readInt16BE", "readInt32LE", "readInt32BE", "readFloatLE", "readFloatBE", "readDoubleLE", "readDoubleBE",
    "readBigUInt64LE", "readBigUInt64BE", "readBigInt64LE", "readBigInt64BE", "readUint8", "readUint32BE"];
for (const name of reads) {
    for (const offset of [undefined, 0, 1, 4, 1.0, 11, 12, -1, 1.5, "1", NaN, null]) attempt(`${name} ${String(offset)}`, () => b[name](offset));
}
for (const name of ["readUIntLE", "readUIntBE", "readIntLE", "readIntBE"]) {
    for (const [offset, width] of [[0, 1], [1, 3], [2, 6], [7, 5], [0, 7], [0, 0], [undefined, 2], [0, "2"], [0, 2.5]]) {
        attempt(`${name} ${offset} ${width}`, () => b[name](offset, width));
    }
}

const w = Buffer.alloc(12);
const writes = [
    ["writeUInt8", [255], [256], [-1], [1.9], ["7"], [3, 11], [3, 12], [3, -1]],
    ["writeInt8", [-128], [127], [128], [-1.5]],
    ["writeUInt16LE", [65535, 1], [65536, 0], [0x1234, 10], [0x1234, 11]],
    ["writeUInt16BE", [0x1234, 3]],
    ["writeInt16LE", [-32768, 2], [-32769, 2]],
    ["writeInt16BE", [-2, 4]],
    ["writeUInt32LE", [0xdeadbeef, 0], [4294967296, 0], [1, 8], [1, 9]],
    ["writeUInt32BE", [0xdeadbeef, 4]],
    ["writeInt32LE", [-1, 0], [2147483648, 0]],
    ["writeInt32BE", [-123456, 4]],
    ["writeFloatLE", [1.5, 0], [NaN, 4], [1e40, 0], ["2", 0], [Infinity, 8]],
    ["writeFloatBE", [-0.1, 4]],
    ["writeDoubleLE", [Math.PI, 0], [Math.PI, 5]],
    ["writeDoubleBE", [-0, 4], [1, 4.5]],
    ["writeBigUInt64LE", [2n ** 64n - 1n, 0], [2n ** 64n, 0], [-1n, 0], [5, 0]],
    ["writeBigUInt64BE", [0x0102030405060708n, 4]],
    ["writeBigInt64LE", [-(2n ** 63n), 0], [2n ** 63n, 0]],
    ["writeBigInt64BE", [-2n, 4]],
    ["writeUIntLE", [0x123456, 0, 3], [2 ** 48 - 1, 6, 6], [2 ** 48, 6, 6], [1, undefined, 2], [1, 0, 7]],
    ["writeUIntBE", [0x123456, 2, 3]],
    ["writeIntLE", [-0x123456, 0, 3], [-(2 ** 47), 6, 6], [2 ** 47, 6, 6], [-4294967296.5, 0, 6], [-1.5, 0, 5], [-1.5, 0, 3]],
    ["writeIntBE", [-5, 1, 2]],
    ["writeUint16LE", [7, 0]],
];
for (const [name, ...calls] of writes) {
    for (const args of calls) {
        w.fill(0);
        attempt(`${name} ${args.map(String).join(" ")}`, () => [w[name](...args), w.toString("hex")]);
    }
}

const h = Buffer.from("abcabcab\u00e9\u00e9");
const needles = ["c", "ab", "", "\u00e9", "zz", 99, 99.5, 0x163, -157, Buffer.from("ca"), new Uint8Array([98]), Buffer.alloc(0)];
for (const needle of needles) {
    for (const args of [[], [2], [-3], [100], [-100], [NaN], ["latin1"], [0, "utf8"], [0, 4], [3, 7], [0, -1], [0, "ucs2"]]) {
        const label = `${typeof needle === "object" ? `<${Array.from(needle)}>` : String(needle)} ${args.map(String).join(" ")}`;
        attempt(`indexOf ${label}`, () => h.indexOf(needle, ...args));
        attempt(`lastIndexOf ${label}`, () => h.lastIndexOf(needle, ...args));
        attempt(`includes ${label}`, () => h.includes(needle, ...args));
    }
}
const u = Buffer.from("xaxbab\u00e9a", "ucs2");
for (const [needle, offset] of [["a", 0], ["a", 1], ["a", 3], ["b", 7], [Buffer.from("a\0x"), 0], [Buffer.from("\0a"), 0], ["\u00e9", -1]]) {
    attempt(`ucs2 ${JSON.stringify(String(needle))} ${offset}`, () => [u.indexOf(needle, offset, "ucs2"), u.lastIndexOf(needle, offset, "ucs2")]);
}
attempt("indexOf object", () => h.indexOf({}));
attempt("indexOf unknown", () => h.indexOf("a", 0, "bogus"));

const x = Buffer.from("abcd"), y = Buffer.from("abce"), z = Buffer.from("abc");
for (const [a, c] of [[x, y], [y, x], [x, z], [z, x], [x, x], [x, Buffer.from("abcd")], [Buffer.alloc(0), x]]) {
    show(`compare ${a} ${c}`, [a.compare(c), c.compare(a), Buffer.compare(a, c), a.equals(c)]);
}
attempt("compare ranges", () => [x.compare(y, 0, 3), x.compare(y, 0, 3, 0, 3), x.compare(y, 1), x.compare(y, 0, 4, 1, 2), x.compare(y, 2, 2)]);
attempt("compare bad target", () => x.compare("abcd"));
attempt("compare bad start", () => x.compare(y, -1));
attempt("compare bad end", () => x.compare(y, 0, 5));
attempt("compare float", () => x.compare(y, 0.5));
attempt("equals bad", () => x.equals("abcd"));
attempt("Buffer.compare bad", () => Buffer.compare(x, [1]));
attempt("equals uint8", () => x.equals(new Uint8Array([97, 98, 99, 100])));

const f = Buffer.alloc(10);
const fills = [[7], [300], [-1], [1.7], [NaN], ["ab"], ["\u00e9"], [""], ["a", 2], ["a", 2, 5], [9, 3, 5], [9, 5, 3], ["ab", "latin1"],
    ["abc", 1, "hex"], ["6162", "hex"], ["zz", "hex"], [Buffer.from("xy")], [Buffer.alloc(0)], [true], [5, -1], [5, 0, 11],
    [5, 1.5], ["a", "bogus"], ["a", 0, 10, 5], [new Uint16Array([0x4142])], ["\u{1F600}"], [5, undefined, 3],
    ["ab", undefined, 3, "hex"], ["\ud800"]];
for (const args of fills) {
    f.fill(0);
    attempt(`fill ${args.map(String).join(" ")}`, () => [f.fill(...args) === f, f.toString("hex")]);
}

const src = Buffer.from("abcdefgh");
const copies = [[], [2], [2, 3], [2, 3, 5], [0, 6], [9], [0, 0, 20], [1.5], [-1], [0, 9], [0, -1], [0, 2, 1], [0, 0, -1],
    [0, "2"], [0, 0, NaN], [9e15]];
for (const args of copies) {
    const target = Buffer.alloc(6);
    attempt(`copy ${args.map(String).join(" ")}`, () => [src.copy(target, ...args), target.toString("hex")]);
}
attempt("copy self", () => { const s = Buffer.from("abcdef"); return [s.copy(s, 2, 0, 4), s.toString()]; });
attempt("copy bad", () => src.copy([1, 2]));
attempt("copy into uint16", () => { const t = new Uint16Array(2); return [src.copy(t), Array.from(t)]; });

const wb = Buffer.alloc(8);
const texts = [["hello"], ["h\u00e9llo w"], ["abc", 6], ["abc", 7], ["abc", 2, 1], ["abc", 2, 10], ["abc", "latin1"],
    ["abc", 1, "hex"], ["6162zz", 0, "hex"], ["aGVsbG8=", 1, "base64"], ["\u{1F600}x", 0, 3, "ucs2"], ["\u00e9\u00e9\u00e9", 0, 5],
    ["\u00e9\u00e9\u00e9", 0, 5, "utf8"], ["abc", 0, 3, "bogus"], [5], ["a", 1.5], ["abc", "ascii"], ["\u{1F600}", 0, 3],
    ["\ud800z", 0], ["abc", undefined, undefined, "latin1"], ["abc", 0, undefined, "UTF8"]];
for (const args of texts) {
    wb.fill(0);
    attempt(`write ${args.map(String).join(" ")}`, () => [wb.write(...args), wb.toString("hex")]);
}

for (const width of [16, 32, 64]) {
    for (const length of [0, 8, 16, 6]) {
        const s = Buffer.from(Array.from({ length }, (_, i) => i));
        attempt(`swap${width} ${length}`, () => s[`swap${width}`]().toString("hex"));
    }
}

show("toJSON", Buffer.from("hi!").toJSON());
show("toJSON empty", Buffer.alloc(0).toJSON());
show("JSON", JSON.stringify({ b: Buffer.from([1, 2]) }));

attempt("concat", () => Buffer.concat([Buffer.from("ab"), new Uint8Array([99]), Buffer.alloc(0)]).toString());
attempt("concat length", () => Buffer.concat([Buffer.from("ab"), Buffer.from("cd")], 3).toString());
attempt("concat longer", () => Buffer.concat([Buffer.from("ab")], 4).toString("hex"));
attempt("concat empty", () => Buffer.concat([], 5).length);
attempt("concat bad list", () => Buffer.concat("ab"));
attempt("concat bad item", () => Buffer.concat([Buffer.from("a"), "b"]));
attempt("concat bad length", () => Buffer.concat([Buffer.from("a")], -1));
attempt("concat is buffer", () => Buffer.isBuffer(Buffer.concat([new Uint8Array(2)])));

for (const [value, enc] of [["h\u00e9llo"], ["h\u00e9llo", "latin1"], ["\u{1F600}", "ucs2"], ["abcd", "hex"], ["abc", "hex"],
    ["aGVsbG8=", "base64"], ["aGVsbG8", "base64"], ["aGVsbG8=junk", "base64"], ["==", "base64"], ["a", "base64url"],
    ["abc", "bogus"], ["abc", 5], ["abc", null], ["", "hex"], ["\ud800", "utf8"], ["abc", "ASCII"]]) {
    attempt(`byteLength ${JSON.stringify(value)} ${String(enc)}`, () => Buffer.byteLength(value, enc));
}
for (const [label, value] of [["buffer", Buffer.alloc(3)], ["uint16", new Uint16Array(4)], ["arraybuffer", new ArrayBuffer(5)],
    ["dataview", new DataView(new ArrayBuffer(7), 2)], ["number", 5], ["object", {}]]) {
    attempt(`byteLength ${label}`, () => Buffer.byteLength(value));
}

show("aliases", [Buffer.prototype.readUint8 === Buffer.prototype.readUInt8, typeof Buffer.prototype.writeUint32BE]);
show("generic receiver", Buffer.prototype.readUInt16BE.call(new Uint8Array([1, 2]), 0));
let hot = 0;
const hb = Buffer.alloc(64);
for (let i = 0; i < 2000; i++) {
    hb.writeUInt32LE(i, i & 31);
    hot += hb.readUInt32LE(i & 31) + hb.readUInt8(i & 63) + hb.indexOf(0x01) + (hb.equals(hb) ? 1 : 0);
}
show("hot", hot);
