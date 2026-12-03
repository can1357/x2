// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --gc-stress %s
// STDOUT: lazy tables ok

// A Map/Set has no table before its first insertion: lookups, removals, size, clear and
// iteration of one are those of an empty collection, an iterator made before the first
// insertion sees it, and a loop that met only table-less receivers goes on with filled ones.
function check(ok, what) { if (!ok) throw new Error(what); }

const map = new Map();
const entries = map.entries();
map.set('k', 1);
check(JSON.stringify(entries.next()) === '{"value":["k",1],"done":false}', 'iterator made before the first set');
const set = new Set();
const values = set.values();
set.add('v');
check([...values].join() === 'v', 'iterator made before the first add');
const done = new Set();
const ended = done[Symbol.iterator]();
check(ended.next().done, 'empty iterator ends');
done.add(1);
check(ended.next().done, 'ended iterator stays done');

const blank = new Map();
blank.clear();
blank.forEach(() => { throw new Error('forEach of no entry'); });
check(blank.size === 0 && [...blank].length === 0 && [...new Set()].length === 0, 'empty walks');
check(!blank.delete(NaN) && blank.get(undefined) === undefined && !new Set(undefined).has(0), 'empty lookups');
check(new Map(null).size === 0 && structuredClone(new Set()).size === 0, 'empty sources');
let grown = 0;
const growing = new Set();
for (const _ of growing) grown++;
growing.add(0);
for (const item of growing) if (++grown < 4) growing.add(grown);
check(grown === 4 && growing.size === 4, 'additions during the first walk');

class Cache extends Map {}
const cache = new Cache();
check(cache.size === 0 && !cache.has(1) && cache.get(1) === undefined && !cache.delete(1), 'subclass without a table');
cache.set(1, 2);
check(cache.size === 1 && cache.get(1) === 2, 'subclass after its first set');

// One site sees table-less receivers first, then a mix, then the same receiver filled.
function probe(count, fillFrom, every) {
    let total = 0;
    for (let i = 0; i < count; i++) {
        const seen = new Map();
        const tags = new Set();
        total += seen.size + tags.size + (seen.has(i) ? 100 : 0) + (tags.has(i) ? 100 : 0);
        total += seen.get(i) === undefined ? 1 : 1000;
        total += seen.delete(i) || tags.delete(i) ? 1000 : 0;
        if (i >= fillFrom && i % every === 0) {
            seen.set(i, 2);
            tags.add(i);
            total += seen.size + tags.size + seen.get(i) + (tags.has(i) ? 1 : 0) + (seen.has(i + 1) ? 100 : 0);
            total += seen.delete(i) ? 1 : 1000;
            total += seen.size + (seen.has(i) ? 100 : 0);
        }
        for (const tag of tags) total += tag === i ? 1 : 1000;
    }
    return total;
}
check(probe(400, 400, 1) === 400, 'table-less receivers');
check(probe(400, 200, 3) === 400 + 67 * 7, 'filled receivers after table-less ones');
check(probe(400, 0, 1) === 400 * 8, 'filled receivers');
console.log('lazy tables ok');
