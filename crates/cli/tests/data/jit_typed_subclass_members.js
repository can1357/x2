// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=7 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --deopt-stress %s
// STDOUT: typed subclass members ok
"use strict";

function check(ok, what) {
    if (!ok) throw new Error("FAILED: " + what);
}

class F extends Float64Array {
    sum2() { return this[0] + this[1]; }
}

class Bytes extends Uint8Array {}

// Every member kind on Buffer and user typed-array subclasses, hot in one loop: metadata
// (`length`, `byteLength`, `byteOffset`), indexed loads and stores, a subclass method, a
// method of Buffer.prototype, and a native method of %TypedArray%.prototype.
function members(n, buf, f, b) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        buf[i & 7] = i & 255;
        f[i & 3] = i;
        b[i & 1] = 3;
        total += buf.length + buf.byteLength + buf.byteOffset + buf[(i + 1) & 7];
        total += f.length + f.byteLength + f.byteOffset + f.sum2() + f.at(-1);
        total += b.length + b.byteLength + b.subarray(1).length + buf.readUInt8(0);
    }
    return total;
}

function expectMembers(n, off) {
    const buf = new Uint8Array(8), f = new Float64Array(4), b = new Uint8Array(2);
    let total = 0;
    for (let i = 0; i < n; i++) {
        buf[i & 7] = i & 255;
        f[i & 3] = i;
        b[i & 1] = 3;
        total += 8 + 8 + off + buf[(i + 1) & 7];
        total += 4 + 32 + 0 + (f[0] + f[1]) + f[3];
        total += 2 + 2 + 1 + buf[0];
    }
    return total;
}

const backing = Buffer.alloc(16);
const view = backing.subarray(4, 12);
check(members(300, view, new F(4), new Bytes(2)) === expectMembers(300, view.byteOffset), "members");

// The members compiled code takes inline: metadata, elements, a subclass method and
// %TypedArray%.prototype.at (jit_trace_shapes checks this loop makes no generic call).
function hot(n, buf, f) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        buf[i & 7] = i & 255;
        f[i & 3] = i;
        total += buf.length + buf.byteLength + buf.byteOffset + buf[(i + 1) & 7];
        total += f.length + f.byteLength + f.sum2() + f.at(-1);
    }
    return total;
}
{
    const buf = Buffer.alloc(8), f = new F(4), plain = new Uint8Array(8), g = new Float64Array(4);
    let expected = 0;
    for (let i = 0; i < 300; i++) {
        plain[i & 7] = i & 255;
        g[i & 3] = i;
        expected += 8 + 8 + 0 + plain[(i + 1) & 7] + 4 + 32 + (g[0] + g[1]) + g[3];
    }
    check(hot(300, buf, f) === expected, "hot members");
}

// A method patched on the subclass prototype, and on the kind prototype it shadows, mid-loop.
function patched(n, at) {
    const f = new F(4);
    f[0] = 1; f[1] = 2; f[3] = 5;
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) F.prototype.sum2 = function () { return 100; };
        if (i === 2 * at) F.prototype.at = function () { return 1000; };
        total += f.sum2() + f.at(-1);
    }
    F.prototype.sum2 = function () { return this[0] + this[1]; };
    delete F.prototype.at;
    return total;
}
check(patched(300, 100) === 100 * (3 + 5) + 100 * (100 + 5) + 100 * (100 + 1000), "patched prototype methods");

// A Buffer.prototype method replaced mid-loop.
function patchedBuffer(n, at) {
    const buf = Buffer.from([7, 8]);
    const original = Buffer.prototype.readUInt8;
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) Buffer.prototype.readUInt8 = function () { return 50; };
        total += buf.readUInt8(1);
    }
    Buffer.prototype.readUInt8 = original;
    return total;
}
check(patchedBuffer(300, 150) === 150 * 8 + 150 * 50, "patched Buffer method");

// Own properties shadowing a prototype method and the metadata getters mid-loop.
function shadowed(n, at) {
    const f = new F(4), buf = Buffer.alloc(6);
    f[0] = 1; f[1] = 2;
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) {
            f.sum2 = function () { return 10; };
            Object.defineProperty(buf, "length", { value: 99 });
            Object.defineProperty(f, "byteLength", { get() { return 1; } });
        }
        total += f.sum2() + buf.length + f.byteLength;
    }
    return total;
}
check(shadowed(300, 150) === 150 * (3 + 6 + 32) + 150 * (10 + 99 + 1), "own properties shadow");

// A getter defined on the subclass prototype mid-loop hides the shared one.
function getter(n, at) {
    class G extends Int16Array {}
    const g = new G(5);
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) Object.defineProperty(G.prototype, "length", { get() { return 7; } });
        total += g.length + g.byteLength;
    }
    return total;
}
check(getter(300, 150) === 150 * (5 + 10) + 150 * (7 + 10), "subclass prototype getter");

// An unrelated own property (a materialised own table without the name) keeps the members.
function expando(n) {
    const f = new F(2), buf = Buffer.alloc(3);
    f.tag = "x";
    buf.tag = "y";
    f[0] = 4;
    let total = 0;
    for (let i = 0; i < n; i++) total += f.sum2() + f.length + buf.length + buf.readUInt8(2);
    return total;
}
check(expando(300) === 300 * (4 + 2 + 3), "unrelated own properties");

// A detached or resized buffer behind a subclass view changes its metadata mid-loop.
function detached(n, at) {
    const ab = new ArrayBuffer(16);
    const f = new F(ab);
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) ab.transfer();
        total += f.length + f.byteLength + f.byteOffset;
    }
    return total;
}
check(detached(300, 150) === 150 * (2 + 16), "detached buffer");

// A replaced [[Prototype]] on one instance.
function reparented(n, at) {
    const f = new F(2);
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) Object.setPrototypeOf(f, { sum2() { return 9; }, get length() { return 4; } });
        total += f.sum2() + f.length;
    }
    return total;
}
check(reparented(300, 150) === 150 * (0 + 2) + 150 * (9 + 4), "replaced prototype");

console.log("typed subclass members ok");
