// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// STDOUT-FILE: jit_map_set_iteration.out

// Map/Set iterators stepped in traces (their fields and the table's entries in IR, the
// iterator and binding sunk) must keep the live-iterator semantics: entries added before the
// cursor reaches them are visited, deleted ones skipped, a deleted and re-added key comes
// again at the end, `clear` and compaction move positions, and an exhausted iterator stays
// done. Every row also runs hot enough to be traced, and repeats with guard failures.

function fill(n, offset = 0) {
    const m = new Map();
    for (let i = 0; i < n; i++) m.set(i + offset, i * 3 + 1);
    return m;
}

function kinds(rounds) {
    const m = fill(30), s = new Set([5, 'a', 2.5, -0, NaN, 7n]);
    let keys = 0, values = 0, entries = 0, plain = 0, members = '';
    for (let r = 0; r < rounds; r++) {
        for (const k of m.keys()) keys += k;
        for (const v of m.values()) values += v;
        for (const [k, v] of m.entries()) entries += k * v;
        for (const [k, v] of m) plain += k - v;
        let text = '';
        for (const x of s) text += String(x) + ',';
        for (const x of s.values()) text += typeof x;
        for (const [a, b] of s.entries()) text += Object.is(a, b) ? '=' : '!';
        members = text;
    }
    return `${keys} ${values} ${entries} ${plain} ${members}`;
}

// Deletion ahead (holes the cursor skips), deletion behind, re-insertion of a deleted key
// (it comes again at the end), additions (visited) and clear mid-walk.
function mutating(rounds) {
    const log = [];
    for (let r = 0; r < rounds; r++) {
        const m = fill(24);
        const seen = [];
        let moved = false;
        for (const [k, v] of m) {
            seen.push(k);
            if (k === 2) { m.delete(3); m.delete(10); m.delete(1); }
            if (k === 5 && !moved) { moved = true; m.delete(5); m.set(5, v); }
            if (k === 12 && r % 3 === 0) m.set(100 + r, 0);
            if (k === 20 && r % 4 === 1) { m.clear(); m.set(-1, 0); m.set(-2, 0); }
            if (seen.length > 60) break;
        }
        log.push(seen.join('.'));
    }
    return log.filter((row, i) => i < 4 || row !== log[i - 4]).join('|');
}

// Many deletions behind the cursor compact the table while a loop runs over it.
function compacting(rounds) {
    let out = '';
    for (let r = 0; r < rounds; r++) {
        const s = new Set();
        for (let i = 0; i < 200; i++) s.add(i);
        let count = 0, sum = 0;
        for (const x of s) {
            count++;
            sum += x;
            if (x === 150) for (let i = 0; i < 150; i++) s.delete(i);
            if (x === 180 && r % 2) s.add(1000 + r);
        }
        out = `${count}:${sum}:${s.size}`;
    }
    return out;
}

// A manual next() before and after a for…of over the same iterator, a break that leaves
// the iterator mid-table, and an exhausted iterator that stays done when the table grows.
function sharedIterator(rounds) {
    let out = '';
    for (let r = 0; r < rounds; r++) {
        const m = fill(10);
        const it = m.keys();
        const first = it.next().value;
        let partial = 0;
        for (const k of it) { partial += k; if (k === 6) break; }
        const resumed = it.next().value;
        let rest = 0;
        for (const k of it) rest += k;
        const done = it.next().done;
        m.set(99, 0);
        const still = it.next().done;
        let again = 0;
        for (const k of it) again += k;
        out = `${first} ${partial} ${resumed} ${rest} ${done} ${still} ${again}`;
    }
    return out;
}

// Nested loops over one map and over sets built inside the outer loop.
function nested(rounds) {
    let total = 0;
    const m = fill(12);
    for (let r = 0; r < rounds; r++) {
        for (const [a] of m) {
            for (const [b, w] of m) total += (a * b + w) % 7;
            const inner = new Set([a, a + 1, a + 2]);
            for (const x of inner) total += x;
        }
    }
    return total;
}

// forEach, spread and Array.from, with callbacks that mutate the collection.
function callbacks(rounds) {
    let out = '';
    for (let r = 0; r < rounds; r++) {
        const m = fill(8);
        const visits = [];
        let moved = false;
        m.forEach((v, k, owner) => {
            visits.push(k);
            if (k === 1) owner.delete(2);
            if (k === 4 && !moved) { moved = true; owner.delete(4); owner.set(4, v); }
            if (k === 6 && visits.length < 12) owner.set(50 + visits.length, 0);
        });
        const s = new Set([3, 1, 4, 1, 5, 9, 2, 6]);
        const spread = [...s];
        const pairs = [...m].map(([k, v]) => k + v);
        const mapped = Array.from(s, (x, i) => {
            if (x === 4) s.delete(9);
            if (x === 5) s.add(77);
            return x * 10 + i;
        });
        const keys = Array.from(m.keys());
        out = `${visits.join(',')} ${spread.join(',')} ${pairs.join(',')} ${mapped.join(',')} ${keys.join(',')}`;
    }
    return out;
}

// A throwing Array.from callback closes the iterator through %MapIteratorPrototype%.return.
function closing() {
    const proto = Object.getPrototypeOf(new Map().entries());
    let closed = 0, receiverKind = '';
    proto.return = function () {
        closed++;
        receiverKind = Object.prototype.toString.call(this) + ':' + JSON.stringify([...this]);
        return {};
    };
    const m = fill(5);
    let caught = '';
    try {
        Array.from(m, ([k]) => { if (k === 2) throw new Error('stop at ' + k); return k; });
    } catch (e) {
        caught = e.message;
    }
    delete proto.return;
    return `${closed} ${receiverKind} ${caught}`;
}

// The iteration protocol can be replaced; loops traced before see the change.
function replacedNext(rounds) {
    const proto = Object.getPrototypeOf(new Set().values());
    const original = proto.next;
    let out = '';
    for (let r = 0; r < rounds; r++) {
        if (r === rounds - 2) proto.next = function () {
            const step = original.call(this);
            return step.done ? step : { value: step.value * 100, done: false };
        };
        let sum = 0;
        for (const x of new Set([1, 2, 3])) sum += x;
        out += sum + ',';
    }
    proto.next = original;
    return out;
}

console.log(kinds(40));
console.log(mutating(40));
console.log(compacting(30));
console.log(sharedIterator(40));
console.log(nested(30));
console.log(callbacks(30));
console.log(closing());
console.log(replacedNext(30));
