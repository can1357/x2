// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: lru ok

// LRU caches on a Map and a Set with keys that hit and miss: `has` as a value, the touch
// (delete and re-insert) and the eviction of the oldest key (`delete(keys().next().value)`),
// with Number and BigInt keys. The eviction deletes without a probe only when nothing touched
// the table since the oldest key was read.
function check(ok, what) { if (!ok) throw new Error(what); }

class LRU {
    constructor(size) { this.size = size; this.m = new Map(); }
    get(key) {
        if (this.m.has(key)) {
            const v = this.m.get(key);
            this.m.delete(key);
            this.m.set(key, v);
            return v;
        }
        return null;
    }
    put(key, value) {
        if (this.m.has(key)) this.m.delete(key);
        else if (this.m.size >= this.size) this.m.delete(this.m.keys().next().value);
        this.m.set(key, value);
    }
}

// A model with arrays: the same hits and the same final order.
function model(ops, size) {
    const order = [];
    let hit = 0;
    for (const [put, k] of ops) {
        const at = order.indexOf(k);
        if (put) {
            if (at >= 0) order.splice(at, 1); else if (order.length >= size) order.shift();
            order.push(k);
        } else if (at >= 0) {
            order.splice(at, 1);
            order.push(k);
            hit++;
        }
    }
    return hit + ':' + order.join();
}

function ops(n, big) {
    const out = [];
    let s0 = 0n, s1 = 1n;
    for (let i = 0; i < n; i++) {
        s0 = (1103515245n * s0 + 12345n) % (1n << 31n);
        s1 = (1103515245n * s1 + 12345n) % (1n << 31n);
        out.push([true, big ? s0 % 60n : Number(s0 % 60n)], [false, big ? s1 % 60n : Number(s1 % 60n)]);
    }
    return out;
}

function run(list, size) {
    const lru = new LRU(size);
    let hit = 0;
    for (const [put, k] of list) {
        if (put) lru.put(k, k); else if (lru.get(k) !== null) hit++;
    }
    return hit + ':' + [...lru.m.keys()].join();
}
for (const big of [false, true]) {
    const list = ops(3000, big);
    check(run(list, 20) === model(list, 20), 'lru ' + big);
}

// `has` as a value; a Set evicting its oldest member.
function counts(n) {
    const s = new Set(), m = new Map();
    let present = 0;
    for (let i = 0; i < n; i++) {
        const k = (i * 7919) % 97;
        present += s.has(k) + m.has(k);
        if (s.size >= 30) s.delete(s.values().next().value);
        s.add(k);
        m.set(k, i);
        if (m.size > 40) m.delete(m.keys().next().value);
    }
    return present + ':' + [...s].join() + ':' + [...m.keys()].join();
}
check(counts(2000) === (() => {
    const s = [], m = [];
    let present = 0;
    for (let i = 0; i < 2000; i++) {
        const k = (i * 7919) % 97;
        present += s.includes(k) + m.includes(k);
        if (s.length >= 30) s.shift();
        if (!s.includes(k)) s.push(k);
        if (!m.includes(k)) m.push(k);
        if (m.length > 40) m.shift();
    }
    return present + ':' + s.join() + ':' + m.join();
})(), 'has and front eviction');

// The oldest key read, then the table changed before the delete: that delete is an ordinary
// keyed one.
function interleaved(n) {
    const m = new Map();
    for (let i = 0; i < 10; i++) m.set(i, i);
    let out = 0;
    for (let i = 0; i < n; i++) {
        const oldest = m.keys().next().value;
        if (i % 3 === 0) m.delete(oldest + 1);
        if (i % 5 === 0) m.set(oldest, -1);
        m.delete(oldest);
        m.set(100 + i, i);
        out += m.size;
    }
    return out + ':' + [...m.keys()].slice(0, 5).join();
}
check(interleaved(300) === (() => {
    const order = [], vals = new globalThis.Map();
    for (let i = 0; i < 10; i++) { order.push(i); }
    let out = 0;
    const del = (k) => { const at = order.indexOf(k); if (at >= 0) order.splice(at, 1); };
    for (let i = 0; i < 300; i++) {
        const oldest = order[0];
        if (i % 3 === 0) del(oldest + 1);
        if (i % 5 === 0 && !order.includes(oldest)) order.push(oldest);
        del(oldest);
        order.push(100 + i);
        out += order.length;
    }
    return out + ':' + order.slice(0, 5).join();
})(), 'interleaved eviction');

console.log('lru ok');
