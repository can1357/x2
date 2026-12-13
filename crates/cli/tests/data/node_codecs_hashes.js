// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: node_codecs_hashes.out
// Buffer and TextEncoder/TextDecoder encodings, and node:crypto hashes, on short and 1 KiB
// inputs and their edge cases; the expected output is node's.
"use strict";
const { Buffer } = require("node:buffer");
const crypto = require("node:crypto");

const show = (label, value) => console.log(label, typeof value === "string" ? JSON.stringify(value) : value);
const attempt = (label, run) => {
    try {
        show(label, run());
    } catch (error) {
        console.log(label, "throws", error.name, error.code);
    }
};

const short = "hello, wörld \u{1F600} \ud800!";
const long = "abcdefghijklmnopqrstuvwxyz012345".repeat(32);
const encodings = ["utf8", "UTF-8", "ucs2", "utf16le", "latin1", "binary", "ascii", "hex", "base64", "base64url"];
for (const text of [short, long, ""]) {
    for (const encoding of encodings) {
        const bytes = Buffer.from(text, encoding);
        show(`from ${encoding} ${text.length}`, bytes.length + " " + bytes.toString("hex").slice(0, 64));
        show(`toString ${encoding} ${text.length}`, bytes.toString(encoding).slice(0, 80));
    }
}
const bytes = Buffer.from([0xef, 0xbb, 0xbf, 0x68, 0xc3, 0x28, 0xe2, 0x82, 0xff, 0x80, 0x41, 0xf0, 0x9f, 0x98]);
for (const encoding of [undefined, ...encodings]) show(`raw ${encoding}`, bytes.toString(encoding));
show("range", bytes.toString("hex", 2, 6));
show("range NaN", bytes.toString("hex", NaN, NaN));
show("range float", bytes.toString("hex", 1.7, 4.2));
show("range negative", bytes.toString("hex", -3, 100));
show("range past", bytes.toString("hex", 20));
show("range string", bytes.toString("hex", "1", "3"));
show("range empty unknown", bytes.toString("bogus", 5, 2));
show("empty unknown", Buffer.alloc(0).toString("bogus"));
attempt("unknown", () => bytes.toString("bogus"));
attempt("unknown empty name", () => bytes.toString(""));
attempt("unknown from", () => Buffer.from("x", "bogus"));
show("from empty name", Buffer.from("x", "").length);
show("from number encoding", Buffer.from("xyz", 5).length);
for (const text of ["aGVsbG8=", "aGVsbG8", "aGV sbG8", "aGVs\nbG8=", "aGVsbG8=junk", "a-_b", "a+/b", "Zg", "Z", "!!!", "aGVsbG8\u0100"]) {
    show(`base64 ${JSON.stringify(text)}`, Buffer.from(text, "base64").toString("hex"));
}
for (const text of ["0a1B", "0a1", "0a1g22", "zz", "\u0130a"]) show(`hex ${JSON.stringify(text)}`, Buffer.from(text, "hex").toString("hex"));

const encoder = new TextEncoder();
show("encode", encoder.encode(short).join(","));
show("encode lone", encoder.encode("\udc00x\ud800").join(","));
const target = new Uint8Array(5);
show("encodeInto", JSON.stringify(encoder.encodeInto("ab\u00e9cd", target)) + " " + target.join(","));
show("encodeInto ascii", JSON.stringify(encoder.encodeInto("abcdefgh", target)) + " " + target.join(","));
const decoder = new TextDecoder();
show("decode", decoder.decode(encoder.encode(short)));
show("decode bom", decoder.decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x41])));
show("decode ignoreBOM", new TextDecoder("utf-8", { ignoreBOM: true }).decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x41])));
show("decode invalid", decoder.decode(bytes));
attempt("decode fatal", () => new TextDecoder("utf-8", { fatal: true }).decode(bytes));
show("decode latin1", new TextDecoder("latin1").decode(new Uint8Array([0x80, 0x9f, 0xe9])));
show("decode utf-16le", new TextDecoder("utf-16le").decode(new Uint8Array([0xff, 0xfe, 0x41, 0x00, 0x00, 0xd8])));
show("decode view", decoder.decode(new DataView(encoder.encode("xyz").buffer, 1)));
show("decode arraybuffer", decoder.decode(encoder.encode("abc").buffer));
show("decode empty", decoder.decode());
attempt("decode string", () => decoder.decode("abc"));
const stream = new TextDecoder();
const pieces = [[0xef, 0xbb], [0xbf, 0xe2, 0x82], [0xac, 0xf0], [0x9f, 0x98, 0x80]];
show("stream", pieces.map((piece) => stream.decode(new Uint8Array(piece), { stream: true })).join("|") + "|" + stream.decode());
show("after stream", stream.decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x42])));

for (const algorithm of ["md5", "sha1", "sha256", "sha512", "RSA-SHA256", "sha3-256", "shake128"]) {
    for (const input of [short, long, Buffer.from(long), new Uint16Array([1, 2, 3])]) {
        const size = typeof input === "string" ? input.length : input.byteLength;
        show(`${algorithm} ${size} hex`, crypto.createHash(algorithm).update(input).digest("hex"));
        show(`${algorithm} ${size} base64`, crypto.createHash(algorithm).update(input).digest("base64"));
        show(`${algorithm} ${size} hash`, crypto.hash(algorithm, input));
    }
    show(`${algorithm} buffer`, crypto.createHash(algorithm).update("x").digest().toString("base64url"));
    show(`${algorithm} latin1`, crypto.createHash(algorithm).update("x", "latin1").digest("latin1").length);
    show(`${algorithm} HEX`, crypto.createHash(algorithm).update("abc").digest("HEX"));
    show(`${algorithm} unknown`, Buffer.isBuffer(crypto.createHash(algorithm).update("abc").digest("bogus")));
    show(`${algorithm} hash buffer`, crypto.hash(algorithm, "abc", "buffer").length);
}
const hash = crypto.createHash("sha256").update("ab");
const copy = hash.copy();
show("copy", hash.update("c").digest("hex") === crypto.hash("sha256", "abc") && copy.digest("hex") === crypto.hash("sha256", "ab"));
attempt("after digest", () => hash.update("x"));
attempt("hex odd", () => crypto.createHash("md5").update("abc", "hex"));
show("hex even", crypto.createHash("md5").update("abcd", "hex").digest("hex"));
attempt("bad data", () => crypto.createHash("md5").update(42));
attempt("arraybuffer data", () => crypto.createHash("md5").update(new ArrayBuffer(4)));
attempt("bad digest", () => crypto.createHash("nope"));
attempt("xof length", () => crypto.createHash("sha256", { outputLength: 16 }));
show("xof", crypto.createHash("shake256", { outputLength: 8 }).update("a").digest("hex"));
for (const key of ["key", "", "k".repeat(200), Buffer.from([1, 2, 3])]) {
    show(`hmac ${key.length}`, crypto.createHmac("sha256", key).update(short).digest("hex"));
    show(`hmac md5 ${key.length}`, crypto.createHmac("md5", key).update(long).digest("base64"));
}
const mac = crypto.createHmac("sha1", "k").update("x");
show("hmac twice", mac.digest("hex") + " " + JSON.stringify(mac.digest("hex")) + " " + mac.digest().length);
attempt("hmac bad digest", () => crypto.createHmac("nope", "k"));
