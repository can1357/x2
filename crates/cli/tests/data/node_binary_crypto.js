// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: node_binary_crypto.out
// TextEncoder/TextDecoder, atob, node:crypto randomness, timingSafeEqual, structuredClone of
// an ArrayBuffer and SHA digests across block boundaries; the expected output is node's.
"use strict";
const crypto = require("node:crypto");
const { Buffer } = require("node:buffer");

const attempt = (label, run) => {
    try {
        console.log(label, JSON.stringify(run()));
    } catch (error) {
        console.log(label, "throws", error.name, error.code, error.message);
    }
};

// TextEncoder.
const encoder = new TextEncoder();
for (const input of [undefined, "", "abc", "h\u00e9llo \u2713", "\ud83d\ude00", "\ud800x", 12.5, null, true, { toString: () => "obj" }]) {
    attempt(`encode ${String(input)}`, () => Array.from(encoder.encode(input)));
}
attempt("encode no argument", () => Array.from(encoder.encode()));
attempt("encode symbol", () => {
    try {
        return encoder.encode(Symbol("s"));
    } catch (error) {
        return error.name;
    }
});
attempt("encode descriptor", () => {
    const descriptor = Object.getOwnPropertyDescriptor(TextEncoder.prototype, "encode");
    return [typeof descriptor.value, descriptor.enumerable, descriptor.writable, descriptor.configurable];
});
for (const [text, size] of [["abc", 8], ["h\u00e9llo", 3], ["\ud83d\ude00z", 3], ["\ud83d\ude00z", 4], ["\ud800", 3], ["", 2]]) {
    const out = new Uint8Array(size);
    attempt(`encodeInto ${JSON.stringify(text)} ${size}`, () => {
        const result = encoder.encodeInto(text, out);
        return [Object.keys(result), result, Array.from(out)];
    });
}
class Bytes extends Uint8Array {}
attempt("encodeInto subclass", () => encoder.encodeInto("hi", new Bytes(4)));

// TextDecoder, whole decodes.
const utf16 = (units, little = true) => {
    const bytes = [];
    for (const unit of units) bytes.push(...(little ? [unit & 255, unit >> 8] : [unit >> 8, unit & 255]));
    return new Uint8Array(bytes);
};
const samples = {
    plain: utf16([0x68, 0x69]),
    bom: utf16([0xfeff, 0x68]),
    bomTwice: utf16([0xfeff, 0xfeff, 0x68]),
    lone: utf16([0x68, 0xd800, 0x69]),
    loneLow: utf16([0xdc00]),
    pair: utf16([0xd83d, 0xde00]),
    odd: new Uint8Array([0x68, 0x00, 0x69]),
    wide: utf16([0x4e2d, 0x6587]),
    empty: new Uint8Array(0),
};
for (const label of ["utf-16le", "utf-16be"]) {
    for (const options of [{}, { fatal: true }, { ignoreBOM: true }]) {
        const decoder = new TextDecoder(label, options);
        for (const [name, bytes] of Object.entries(samples)) {
            const input = label === "utf-16be" ? new Uint8Array(Array.from(bytes, (_, i) => bytes[i ^ 1] ?? 0)) : bytes;
            attempt(`decode ${label} ${JSON.stringify(options)} ${name}`, () => {
                const text = decoder.decode(input);
                return [text.length, Array.from(text, (c) => c.codePointAt(0).toString(16))];
            });
        }
    }
}
attempt("decode utf-16le arraybuffer", () => new TextDecoder("utf-16le").decode(utf16([0x41, 0x42]).buffer));
attempt("decode utf-16le dataview", () => new TextDecoder("utf-16le").decode(new DataView(utf16([0x41, 0x42, 0x43]).buffer, 2)));
attempt("decode latin1", () => new TextDecoder("latin1").decode(new Uint8Array([0x68, 0xe9, 0x80, 0x9f])));
attempt("decode utf-8 fatal", () => new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array([0xc3])));
attempt("decode utf-8 bom", () => new TextDecoder().decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x41])));

// atob.
for (const input of ["", "YQ==", "YQ", "YQ=", "YR==", "Y Q = =", " \tYW\nJj\fZA\r", "YWJjZA==", "YWJjZA=", "a===", "Y", "Y\u00e9", "aGVsbG8gd29ybGQ", "////", "-_-_", "YQ==YQ==", "=YQ"]) {
    attempt(`atob ${JSON.stringify(input)}`, () => Array.from(atob(input), (c) => c.charCodeAt(0)));
}
attempt("atob long", () => atob(btoa("x".repeat(1000))).length);
attempt("atob number", () => atob(1234));

// Randomness: shapes only.
const uuid = crypto.randomUUID();
console.log("uuid", /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(uuid), uuid !== crypto.randomUUID());
console.log("uuid cache option", crypto.randomUUID({ disableEntropyCache: true }).length);
attempt("uuid bad option", () => crypto.randomUUID({ disableEntropyCache: 1 }));
const seen = new Set();
for (let i = 0; i < 300; i++) seen.add(crypto.randomUUID());
console.log("uuids distinct", seen.size);
for (const size of [0, 1, 16, 1023, 1024, 5000]) {
    const bytes = crypto.randomBytes(size);
    console.log("randomBytes", size, Buffer.isBuffer(bytes), bytes.length);
}
attempt("randomBytes negative", () => crypto.randomBytes(-1));
const target = new Uint8Array(32);
crypto.randomFillSync(target, 8, 8);
console.log("randomFillSync untouched", target.subarray(0, 8).every((b) => b === 0), target.subarray(16).every((b) => b === 0));
const big = new Uint8Array(64).fill(0);
crypto.randomFillSync(new DataView(big.buffer, 16, 16));
console.log("randomFillSync view", big.subarray(0, 16).every((b) => b === 0), big.subarray(32).every((b) => b === 0));
crypto.randomFillSync(new Uint32Array(4), 1, 2);
console.log("randomFillSync arraybuffer", crypto.randomFillSync(new ArrayBuffer(8)).byteLength);
for (const make of [
    () => new Uint8Array(16), () => new Int32Array(4), () => new BigUint64Array(2), () => new Uint8ClampedArray(3),
    () => new Bytes(5), () => new Uint8Array(0), () => new Float32Array(2), () => new DataView(new ArrayBuffer(4)),
    () => new Uint8Array(65537), () => new Uint8Array(65536), () => [1, 2],
]) {
    const data = make();
    attempt(`getRandomValues ${data.constructor.name} ${data.length ?? data.byteLength}`, () => crypto.getRandomValues(data) === data);
}
attempt("getRandomValues no argument", () => globalThis.crypto.getRandomValues());
attempt("getRandomValues length", () => globalThis.crypto.getRandomValues.length);
const detached = new Uint8Array(new ArrayBuffer(8));
structuredClone(detached.buffer, { transfer: [detached.buffer] });
attempt("getRandomValues detached", () => crypto.getRandomValues(detached).length);

// timingSafeEqual.
const ab = new Uint8Array([1, 2, 3, 4]).buffer;
for (const [label, a, b] of [
    ["same", Buffer.from("abcd"), Buffer.from("abcd")],
    ["differ", Buffer.from("abcd"), Buffer.from("abce")],
    ["arraybuffer", ab, new Uint8Array([1, 2, 3, 4])],
    ["dataview", new DataView(ab), new Uint16Array([0x0201, 0x0403])],
    ["empty", new Uint8Array(0), new ArrayBuffer(0)],
    ["lengths", Buffer.from("ab"), Buffer.from("abc")],
    ["string", "abcd", Buffer.from("abcd")],
    ["second", Buffer.from("abcd"), [1, 2, 3, 4]],
]) {
    attempt(`timingSafeEqual ${label}`, () => crypto.timingSafeEqual(a, b));
}

// structuredClone of an ArrayBuffer.
const original = new Uint8Array([5, 6, 7]).buffer;
const copy = structuredClone(original);
new Uint8Array(original)[0] = 9;
console.log("clone", copy !== original, copy instanceof ArrayBuffer, Array.from(new Uint8Array(copy)));
const resizable = new ArrayBuffer(2, { maxByteLength: 8 });
const resized = structuredClone(resizable);
console.log("clone resizable", resized.resizable, resized.maxByteLength, resized.byteLength);
const gone = new ArrayBuffer(4);
structuredClone(gone, { transfer: [gone] });
attempt("clone detached", () => structuredClone(gone));
attempt("clone null options", () => structuredClone(new ArrayBuffer(3), null).byteLength);
const shared = new SharedArrayBuffer(4);
console.log("clone shared", structuredClone(shared) instanceof SharedArrayBuffer);

// Digests across block boundaries and in pieces.
for (const algorithm of ["sha1", "sha256", "sha512", "md5"]) {
    const rows = [];
    for (const length of [0, 1, 55, 56, 63, 64, 65, 127, 128, 129, 1000, 65537]) {
        rows.push(crypto.createHash(algorithm).update(Buffer.alloc(length, length & 255)).digest("hex").slice(0, 16));
    }
    const pieces = crypto.createHash(algorithm);
    for (let i = 0; i < 300; i++) pieces.update(Buffer.alloc(i % 97, i & 255));
    rows.push(pieces.digest("hex").slice(0, 16));
    rows.push(crypto.createHash(algorithm).update(Buffer.alloc(1 << 20, 0x61)).digest("hex").slice(0, 16));
    rows.push(crypto.createHmac(algorithm, "key").update("The quick brown fox").digest("hex").slice(0, 16));
    console.log(algorithm, rows.join(" "));
}
console.log("sha1 abc", crypto.createHash("SHA1").update("abc").digest("hex"));
console.log("sha-256", crypto.createHash("sha-256").update("abc").digest("base64"));
