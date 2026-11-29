// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 --deopt-stress %s
// STDOUT: 57600 28251 0 40000 57076 0 40000 12330 0 32000 32 45 128 0 16000 0 128 19015 0 23200

// Typed array loops compiled while no buffer has ever shrunk rely on that instead of checking
// each view's bounds: a detach, a transfer or a shrinking resize afterwards (between calls,
// from a call inside the loop, or of a buffer the loop's views do not even use) must still
// make every view over the lost bytes read `undefined` and ignore stores.
"use strict";

function sum(view, n) {
    let s = 0;
    for (let i = 0; i < n; i++) {
        const x = view[i];
        s += x === undefined ? 1000 : x;
    }
    return s;
}

function fill(view, n, v) {
    for (let i = 0; i < n; i++) view[i] = v + i;
    return view.length;
}

// A loop calling after its accesses: the next iteration reads before calling again.
function visit(view, n, hook) {
    let s = 0;
    for (let i = 0; i < n; i++) {
        const x = view[i];
        s += x === undefined ? 1000 : x;
        view[i] = i;
        hook(i);
    }
    return s;
}

// A loop resizing its buffer after each access (a call inside the trace's loop).
function regrow(view, buffer, n, sizes) {
    let s = 0;
    for (let i = 0; i < n; i++) {
        const x = view[i];
        s += x === undefined ? 1000 : x;
        view[i] = i + 1;
        buffer.resize(sizes[i]);
    }
    return s;
}

// A loop with a call in its body: the callback may shrink the buffer mid-loop.
function scan(view, n, hook) {
    let s = 0;
    for (let i = 0; i < n; i++) {
        hook(i);
        const x = view[i];
        s += x === undefined ? 1000 : x;
        view[i] = i;
    }
    return s;
}

const out = [];
{
    // Hot loops over fresh views, before any shrink.
    let t = 0;
    for (let k = 0; k < 30; k++) {
        const a = new Int32Array(32);
        fill(a, 32, k);
        t += sum(a, 32) + scan(a, 32, () => {});
    }
    out.push(t);
}
{
    // The loop calls resize on every iteration (a call the trace makes); one call shrinks.
    const buffer = new ArrayBuffer(160, { maxByteLength: 160 });
    const view = new Int32Array(buffer, 0, 40);
    let size = 160, t = 0;
    const resize = () => { buffer.resize(size); };
    const full = new Array(40).fill(160), part = new Array(40).fill(160);
    for (let i = 20; i < 40; i++) part[i] = 64;
    for (let k = 0; k < 12; k++) t += regrow(view, buffer, 40, full);
    t += regrow(view, buffer, 40, part);
    out.push(t, view.length, sum(view, 40));
    buffer.resize(160);
    t = 0;
    for (let k = 0; k < 12; k++) t += visit(view, 40, resize) + scan(view, 40, resize);
    size = 64;
    t += visit(view, 40, resize);
    out.push(t, view.length, sum(view, 40));
}
{
    // A resizable buffer shrunk from inside the loop's call, then read after it.
    const buffer = new ArrayBuffer(128, { maxByteLength: 256 });
    const view = new Int32Array(buffer, 0, 32);
    fill(view, 32, 7);
    const r = scan(view, 32, (i) => { if (i === 20) buffer.resize(40); });
    out.push(r, view.length, sum(view, 32));
    buffer.resize(256);
    out.push(view.length, sum(view, 32));
}
{
    // A transfer between calls detaches the source: its old views read undefined.
    const a = new Float64Array(16);
    fill(a, 16, 0.5);
    const before = sum(a, 16);
    const moved = a.buffer.transfer();
    const fresh = new Float64Array(moved);
    out.push(before, a.length, sum(a, 16), fill(a, 16, 3), sum(fresh, 16));
}
{
    // structuredClone with a transfer list, from inside the loop's call.
    const a = new Uint8Array(24);
    fill(a, 24, 1);
    const r = scan(a, 24, (i) => { if (i === 5) structuredClone(a.buffer, { transfer: [a.buffer] }); });
    out.push(r, a.length);
}
{
    // Unrelated buffers shrinking do not change other views' results.
    let t = 0;
    for (let k = 0; k < 20; k++) {
        const a = new Int16Array(40);
        fill(a, 40, k);
        if (k % 5 === 0) new ArrayBuffer(8, { maxByteLength: 16 }).resize(0);
        t += sum(a, 40);
    }
    out.push(t);
}
console.log(out.join(' '));
