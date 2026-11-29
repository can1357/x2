// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: jit_collection_loops.js.out

// for…of over Map/Set iterators stepped in IR (js_table_iter_entry), and startsWith/endsWith
// with a computed needle (js_str_affix): results must match the interpreter's under mutation.
function check(ok, what) { if (!ok) throw new Error(what); }

function entries(map) {
    let out = 0;
    for (let r = 0; r < 20; r++) for (const [k, v] of map) out += k.length + v.n;
    return out;
}
function keysValues(map, set) {
    let out = '';
    for (let r = 0; r < 20; r++) {
        let n = 0;
        for (const k of map.keys()) n += k.length;
        for (const v of map.values()) n += v.n;
        for (const s of set) n += s;
        for (const [a, b] of set.entries()) n += a - b;
        out = `${n}`;
    }
    return out;
}
function freshCollections(n) {
    let last = null;
    for (let i = 0; i < n; i++) {
        const m = new Map(), s = new Set();
        if (m.size !== 0 || s.size !== 0 || last === s) throw Error('shared collection');
        m.set(i, s);
        s.add(m);
        if (m.get(i) !== s || !s.has(m)) throw Error('lost collection storage');
        last = s;
    }
    return last;
}
check(freshCollections(200).size === 1, 'fresh default constructors');
const map = new Map();
for (let i = 0; i < 40; i++) map.set(`key${i}`, { n: i });
const set = new Set();
for (let i = 0; i < 40; i++) set.add(i * 3);
check(entries(map) === 20 * (10 * 4 + 30 * 5 + 780), 'entries');
check(keysValues(map, set) === `${10 * 4 + 30 * 5 + 780 + 3 * 780}`, 'keys/values/set');

// Both counts must reload after structural changes. An overwrite does not grow a Map.
function sizes(m, s) {
    let checksum = 0;
    for (let i = 0; i < 2000; ++i) {
        m.set(i, i); s.add(i);
        checksum += m.size + s.size;
        m.set(i, -i);
        m.delete(i); s.delete(i);
        checksum += m.size + s.size;
    }
    return checksum;
}
check(sizes(new Map(), new Set()) === 4000, 'live size after insertion and deletion');

// Mutation while iterating: deletions ahead (holes), additions (visited), compaction and clear.
function mutating(rounds) {
    const log = [];
    for (let r = 0; r < rounds; r++) {
        const m = new Map();
        for (let i = 0; i < 60; i++) m.set(i, i);
        let seen = 0, sum = 0;
        for (const [k, v] of m) {
            seen++;
            sum += v;
            if (k === 5) for (let j = 6; j < 40; j++) m.delete(j);
            if (k === 45) m.set(100 + r, 1);
            if (k === 50 && r % 2) m.clear();
        }
        log.push(`${seen}:${sum}`);
    }
    return log.join(',');
}
const expected = [];
for (let r = 0; r < 12; r++) {
    // 0..5, then 40..59 (51 cut at clear on odd rounds), then the added key.
    const odd = r % 2 === 1;
    const kept = [0, 1, 2, 3, 4, 5];
    for (let k = 40; k < 60 && (!odd || k <= 50); k++) kept.push(k);
    if (!odd) kept.push(1);
    expected.push(`${kept.length}:${kept.reduce((a, b) => a + b, 0)}`);
}
check(mutating(12) === expected.join(','), `mutation ${mutating(12)}`);

// A loop left early keeps its iterator's place; a second loop resumes it.
function resumed() {
    let out = '';
    for (let r = 0; r < 10; r++) {
        const it = map.keys();
        for (const k of it) if (k === 'key3') break;
        let rest = 0;
        for (const k of it) rest++;
        out = `${rest}`;
    }
    return out;
}
check(resumed() === '36', 'resumed iterator');

function affixes(words, cut) {
    let starts = 0, ends = 0;
    for (let r = 0; r < 20; r++) {
        for (const w of words) {
            const head = `${w.slice(0, cut)}`;
            const tail = w.slice(w.length - cut);
            if (w.startsWith(head)) starts++;
            if (w.endsWith(tail)) ends++;
            if (w.startsWith(`${head}@`)) starts += 100;
            if (head.startsWith(w + 'x')) starts += 1000;
        }
    }
    return `${starts}/${ends}`;
}
check(affixes(['alpha', 'beta', 'gamma'], 2) === '60/60', 'latin1 affixes');
check(affixes(['Ωmega', 'x😀y', '😀'], 1) === '60/60', 'wide affixes');
check('😀'.startsWith('\ud83d') && '😀'.endsWith('\ude00') && !'a'.startsWith('ab'), 'surrogate units');
console.log('collection loops ok');
