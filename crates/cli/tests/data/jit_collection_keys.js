// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: strings 3168 84 54
// STDOUT: numbers 9 true true true
// STDOUT: objects 600 300 585
// STDOUT: mixed 197 100 200
// STDOUT: iteration 1,3,5,7,9,10,11,12|2:b,4:d,6:f
// STDOUT: collection keys ok

// Map/Set keys under SameValueZero in loops hot enough to be compiled: strings built afresh for
// every lookup (equal by content, never the same object), -0/+0/NaN and integral floats, class
// instances and other objects (identity) at sites that also meet equal-valued BigInts, and
// deletion while iterating. Each result is checked against an association list.
function check(ok, what) { if (!ok) throw new Error(what); }

/** The value of the first pair of `pairs` whose key is SameValueZero `key`. */
function assoc(pairs, key) {
    for (const [k, v] of pairs) {
        if (k === key || (k !== k && key !== key)) return v;
    }
    return undefined;
}

// Fresh template keys: a cache per node, keyed by `${width}x${height ?? ""}`, as a paint cache.
function sizeKey(width, height) { return `${width}x${height ?? ""}`; }
function lookup(cache, width, height) {
    const size = sizeKey(width, height);
    let entry = cache.get(size);
    if (entry === undefined) {
        entry = { size, hits: 0 };
        cache.set(size, entry);
    }
    entry.hits++;
    return entry;
}
function strings() {
    const caches = [];
    for (let i = 0; i < 6; i++) caches.push(new Map());
    const pairs = caches.map(() => []);
    let hits = 0, deleted = 0, added = 0;
    for (let round = 0; round < 100; round++) {
        for (let i = 0; i < 6; i++) {
            // One width most of the time, a second one every third round, a long key (past
            // the short compare) and a two-byte one now and then.
            const width = round % 3 === 2 ? 81 : 80;
            const height = round % 5 === 4 ? "-a-much-longer-height-suffix" : round % 7 === 6 ? "\u00e9\u4e2d" : undefined;
            const before = caches[i].size;
            const entry = lookup(caches[i], width, height);
            if (caches[i].size !== before) {
                added++;
                pairs[i].push([sizeKey(width, height), entry]);
            }
            check(assoc(pairs[i], sizeKey(width, height)) === entry, "fresh key found its entry");
            check(caches[i].has(sizeKey(width, height)), "fresh key has");
            hits += entry.hits;
            // Delete the hinted key now and then: a reinsertion must not find a stale entry.
            if (round % 11 === 10) {
                check(caches[i].delete(sizeKey(width, height)), "fresh key deleted");
                pairs[i] = pairs[i].filter(([k]) => k !== sizeKey(width, height));
                check(!caches[i].has(sizeKey(width, height)), "deleted key gone");
                deleted++;
            }
        }
    }
    const set = new Set();
    for (let i = 0; i < 600; i++) set.add(`k${i % 4}`);
    check(set.size === 4 && set.has(`k${3}`) && !set.has(`k${4}`), "fresh set members");
    return `${hits} ${added} ${deleted}`;
}

function numbers() {
    const map = new Map();
    const keys = [0, -0, NaN, 0 / 0, 1, 1.0, 1.5, 2 ** 31, 2 ** 31 + 0.5, -1, Infinity, -Infinity];
    for (let round = 0; round < 50; round++) {
        for (const key of keys) map.set(key, (map.get(key) ?? 0) + 1);
    }
    check(map.get(0) === 100 && map.get(-0) === 100, "-0 and +0 are one key");
    check(map.get(NaN) === 100, "every NaN is one key");
    check(map.get(1) === 100 && map.get(1.5) === 50, "1.0 is 1");
    check(Object.is([...map.keys()][0], 0), "-0 stored as +0");
    return `${map.size} ${map.has(-0)} ${map.has(NaN)} ${map.has(2 ** 31)}`;
}

class Node {
    constructor(id) { this.id = id; }
}
function objects() {
    const nodes = [], others = [];
    for (let i = 0; i < 30; i++) {
        nodes.push(new Node(i));
        // Plain objects, arrays, functions and symbols are identity keys as well.
        others.push(i % 4 === 0 ? { id: i } : i % 4 === 1 ? [i] : i % 4 === 2 ? () => i : Symbol(`s${i}`));
    }
    const observers = new Set();
    const weak = new WeakMap();
    const map = new Map();
    let found = 0, size = 0, members = 0;
    for (let round = 0; round < 20; round++) {
        for (let i = 0; i < 30; i++) {
            const node = nodes[(i + round) % 30], other = others[i];
            observers.add(node);
            if (round & 1) observers.delete(node);
            map.set(node, i);
            map.set(other, -i);
            if (map.get(node) === i && map.get(other) === -i) found++;
            if (i % 2 === 0) weak.set(node, round);
            if (weak.get(node) !== undefined) members++;
            // An equal-looking but distinct object is another key.
            check(!map.has(new Node(node.id)) && !map.has({ id: i }), "objects compare by identity");
        }
        size += observers.size;
    }
    check(map.size === 60, "one entry per object");
    return `${found} ${size} ${members}`;
}

// One site meets objects and BigInts: equal BigInts are one key, distinct objects are not.
function mixed() {
    const map = new Map();
    const node = new Node(0);
    let hits = 0, big = 0, obj = 0;
    for (let round = 0; round < 300; round++) {
        const key = round % 3 === 0 ? node : round % 3 === 1 ? BigInt(round % 2) * 10n ** 30n + 5n : new Node(round);
        const before = map.get(key);
        map.set(key, (before ?? 0) + 1);
        if (before !== undefined) hits++;
        if (typeof key === "bigint") big++;
        else obj++;
    }
    check(map.get(5n) + map.get(10n ** 30n + 5n) === 100, "BigInts by value");
    check(map.get(node) === 100, "the shared object");
    return `${hits} ${big} ${obj}`;
}

// Entries deleted during iteration are skipped; entries added are visited.
function iteration() {
    const out = [];
    for (let round = 0; round < 30; round++) {
        const set = new Set([1, 2, 3, 4, 5, 6, 7, 8, 9]);
        const seen = [];
        for (const v of set) {
            seen.push(v);
            set.delete(v + 1);
            if (v === 9) set.add(10);
            if (v >= 10 && v < 12) set.add(v + 1);
        }
        const map = new Map([[1, "a"], [2, "b"], [3, "c"], [4, "d"], [5, "e"], [6, "f"]]);
        const kept = [];
        map.forEach((value, key) => { if (key % 2) map.delete(key); else kept.push(`${key}:${value}`); });
        if (round === 29) out.push(`${seen.join(",")}|${kept.join(",")}`);
    }
    return out[0];
}

console.log("strings", strings());
console.log("numbers", numbers());
console.log("objects", objects());
console.log("mixed", mixed());
console.log("iteration", iteration());
console.log("collection keys ok");
