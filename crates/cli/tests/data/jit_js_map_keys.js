// RUN: --jit=off --baseline=off %s
// STDOUT: map keys ok

function check(ok, what) { if (!ok) throw new Error(what); }

// The same LRU on an array: recency order, hits counted.
function model(keys, size) {
    const order = [];
    let hit = 0;
    for (const k of keys) {
        const at = order.indexOf(k);
        if (at >= 0) { order.splice(at, 1); hit++; }
        else if (order.length >= size) order.shift();
        order.push(k);
    }
    return hit + ":" + order.join();
}

// Keys a float LCG computes: integral floats, which SameValueZero makes ints.
function floatLru(n, size) {
    const m = new Map(), keys = [];
    let s = 1, hit = 0;
    for (let i = 0; i < n; i++) {
        s = (s * 1103515245 + 12345) % 2147483648;
        const k = s % 97;
        keys.push(k);
        if (m.has(k)) { const v = m.get(k); m.delete(k); m.set(k, v); hit++; }
        else { if (m.size >= size) m.delete(m.keys().next().value); m.set(k, i); }
    }
    check(hit + ":" + [...m.keys()].join() === model(keys, size), "float-key LRU");
    return hit;
}
check(floatLru(3000, 40) > 0, "float-key LRU hits");

// Distinct BigInt objects of equal value are one key; negative values and BigInts beyond a
// machine word mixed in.
function bigLru(n, size, wide) {
    const m = new Map(), keys = [];
    let s = 1n, hit = 0;
    for (let i = 0; i < n; i++) {
        s = (s * 1103515245n + 12345n) % 2147483648n;
        let k = s % 97n - 48n;
        if (wide && i % 5 === 0) k += 1n << 70n;
        keys.push(k);
        if (m.has(k)) { const v = m.get(k); m.delete(k); m.set(k, v); hit++; }
        else { if (m.size >= size) m.delete(m.keys().next().value); m.set(k, i); }
    }
    check(hit + ":" + [...m.keys()].join() === model(keys, size), "BigInt-key LRU");
    return hit;
}
check(bigLru(3000, 40, false) > 0 && bigLru(3000, 40, true) > 0, "BigInt-key LRU hits");

// BigInt(n) of computed Numbers as keys; a nonintegral Number throws a RangeError mid-loop.
function bigFromNumber(n, size) {
    const m = new Map(), keys = [];
    let s = 1, hit = 0;
    for (let i = 0; i < n; i++) {
        s = (s * 1103515245 + 12345) % 2147483648;
        const k = BigInt(s % 61 - 30);
        keys.push(k);
        if (m.has(k)) { const v = m.get(k); m.delete(k); m.set(k, v); hit++; }
        else { if (m.size >= size) m.delete(m.keys().next().value); m.set(k, i); }
    }
    check(hit + ":" + [...m.keys()].join() === model(keys, size), "BigInt(n)-key LRU");
    let thrown = false;
    try { for (let i = 0; i < 100; i++) BigInt(i < 90 ? i : i + 0.5); } catch (e) { thrown = e instanceof RangeError; }
    return thrown && hit > 0;
}
check(bigFromNumber(3000, 20), "BigInt of Numbers");

// Lookups of computed BigInts that nothing stores, next to the Number of the same value.
function bigReads(n) {
    const m = new Map();
    for (let i = 0; i < 10; i++) { m.set(BigInt(i), "b"); m.set(i, "n"); }
    let b = 0, num = 0, want = 0, s = 3n;
    for (let i = 0; i < n; i++) {
        s = (s * 5n + 1n) % 1024n;
        if (m.get(s % 16n) === "b") b++;
        if (s % 16n < 10n) want++;
        if (m.has(i % 16)) num++;
        if (m.get((s % 16n) * 1n) === "n") throw new Error("a BigInt found a Number key");
    }
    // 125 runs of i % 16, ten of each below 10.
    return b === want && num === 1250 ? b : -1;
}
check(bigReads(2000) > 0, "BigInt and Number keys stay distinct");

// Nonintegral float keys in a Set, -0 against 0, NaN.
function floats(n) {
    const set = new Set(), m = new Map([[0, "zero"], [NaN, "nan"]]);
    let found = 0, zeros = 0, nans = 0;
    for (let i = 0; i < n; i++) {
        const k = (i % 13) + 0.5;
        if (set.has(k)) { set.delete(k); found++; } else set.add(k);
        const z = (i % 3 - 1) * 0.0;
        if (m.get(z) === "zero") zeros++;
        if (m.get(z / z) === "nan") nans++;
    }
    return found + ":" + zeros + ":" + nans + ":" + [...set].join();
}
// Each of the 13 Set keys toggles 77 or 76 times; the 77-time ones stay, in the order of
// their last additions.
check(floats(1000) === "494:1000:1000:0.5,1.5,2.5,3.5,4.5,5.5,6.5,7.5,8.5,9.5,10.5,11.5",
    "float, -0 and NaN keys");

// A live iterator across move-to-back churn and the compactions it causes.
function churn(n) {
    const m = new Map();
    for (let i = 0; i < 50; i++) m.set(i, i);
    const it = m.keys();
    check(it.next().value === 0 && it.next().value === 1, "iterator start");
    let mid;
    for (let r = 0; r < n; r++) {
        if (r === 500) mid = it.next().value;
        const k = (r % 50) * 1.0;
        const v = m.get(k);
        m.delete(k);
        m.set(k, v);
    }
    const expected = [];
    for (let i = 0; i < 50; i++) expected.push((n + i) % 50);
    const rest = [...it].join();
    return mid === 0 && rest === expected.join() && [...m.keys()].join() === rest;
}
check(churn(1000), "live iterator across deletes and compaction");

// The front read on a table that alternates between empty and one entry.
function fronts(n) {
    const m = new Map();
    let undef = 0, sum = 0;
    for (let i = 0; i < n; i++) {
        const k = m.keys().next().value;
        if (k === undefined) { undef++; m.set(i, i); } else { sum += k; m.delete(k); }
    }
    return undef + ":" + sum;
}
check(fronts(100) === "50:2450", "front of an empty and a one-entry table");

// Delete and re-insert keep insertion order: the re-added key goes last.
function reinsert(n) {
    const m = new Map([[1, "a"], [2, "b"], [3, "c"]]);
    for (let i = 0; i < n; i++) {
        const k = (i % 3) + 1;
        m.delete(k);
        m.set(k, String(i));
    }
    return [...m].join(";");
}
check(reinsert(301) === "2,298;3,299;1,300", "re-insertion order");

// WeakMap and WeakSet reads, stores and deletes on object keys, a primitive read, and a
// primitive store that throws.
function weakOps(n) {
    const keys = [];
    for (let i = 0; i < 16; i++) keys.push({ i });
    const wm = new WeakMap(), ws = new WeakSet();
    let total = 0;
    for (let i = 0; i < n; i++) {
        const k = keys[i % 16];
        if (wm.has(k)) { total += wm.get(k); wm.delete(k); } else wm.set(k, i);
        if (ws.has(k)) ws.delete(k); else ws.add(k);
        if (wm.get(i) !== undefined || ws.has(i)) throw new Error("a primitive found an entry");
    }
    let thrown = false;
    try { wm.set(1, 1); } catch (e) { thrown = e instanceof TypeError; }
    return thrown ? total : -1;
}
// Key j is stored at i = j + 32m and read back at i + 16: the stored indices sum.
function weakExpected(n) {
    let total = 0;
    for (let i = 0; i + 16 < n; i += 32) for (let j = 0; j < 16 && i + j + 16 < n; j++) total += i + j;
    return total;
}
check(weakOps(1000) === weakExpected(1000), "WeakMap/WeakSet leaves");

// A Map subclass: its inherited builtins run on the table; a method patched on the subclass
// prototype, or shadowed on the instance, takes effect mid-loop.
class Counter extends Map {
    bump(k) { this.set(k, (this.get(k) || 0) + 1); return this.get(k); }
}
function subclassOps(n, patchAt, shadowAt) {
    const c = new Counter();
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === patchAt) Counter.prototype.get = function () { return 100; };
        if (i === shadowAt) c.bump = function () { return -1; };
        total += c.bump(i % 5);
        if (c.has(i % 7)) total += 1000;
    }
    delete Counter.prototype.get;
    return total + ":" + c.get(0) + ":" + c.size;
}
// m rounds of 5 keys: 5 * m(m+1)/2; keys 0..4 are present when i % 7 < 5 after their bump.
const hits = (n) => { let h = 0; for (let i = 0; i < n; i++) if (i % 7 < 5 && i % 7 <= Math.min(i, 4)) h++; return h; };
check(subclassOps(500, -1, -1) === (5 * 100 * 101 / 2 + 1000 * hits(500)) + ":100:5", "Map subclass leaves");
check(subclassOps(500, 250, -1) === (5 * 50 * 51 / 2 + 250 * 100 + 1000 * hits(500)) + ":101:5",
    "patched subclass method");
check(subclassOps(500, -1, 250) === (5 * 50 * 51 / 2 - 250 + 1000 * hits(500)) + ":50:5",
    "instance attribute shadows a method");

// A patched Map.prototype.get is called from the trace on.
function sumGets(m, n, patchAt) {
    let t = 0;
    for (let i = 0; i < n; i++) {
        if (i === patchAt) Map.prototype.get = function () { return 100; };
        t += m.get((i % 7) * 1.0) ?? 0;
    }
    return t;
}
const original = Map.prototype.get;
const pm = new Map([[0, 1], [1, 1], [2, 1], [3, 1], [4, 1], [5, 1], [6, 1]]);
check(sumGets(pm, 300, -1) === 300, "unpatched get");
check(sumGets(pm, 300, 150) === 150 + 150 * 100, "get patched mid-loop");
Map.prototype.get = original;
check(sumGets(pm, 300, -1) === 300, "restored get");

console.log("map keys ok");
