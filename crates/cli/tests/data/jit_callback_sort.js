import { collect } from 'py:gc';

function check(ok, message) { if (!ok) throw new Error(message); }
function sortKey(row) {
    return row.rank;
}
function compareRank(a, b) {
    return sortKey(a) - sortKey(b);
}

// A guard inside the small callee exits to an inherited getter partway through
// the natural run. This interior element participates in exactly two comparisons.
const monotone = Array.from({length: 2048}, (_, rank) => ({rank}));
let reads = 0;
monotone[1536] = Object.create({get rank() { reads++; return 1536; }});
const monotoneCopy = monotone.toSorted(compareRank);
check(reads === 2 && monotoneCopy !== monotone && monotoneCopy[1536] === monotone[1536], 'natural run getter');

function runsAndMutations() {
    const source = [];
    // Runs of different lengths with duplicates exercise binary insertion, gallops
    // in both directions, and the transition back to one comparison per element.
    for (let i = 0; i < 960; i++) {
        const block = (i / 96) | 0;
        const rank = block % 3 === 0 ? i % 96 : block % 3 === 1 ? 95 - i % 96 : (i * 311) % 97;
        source[i] = {rank, id: i};
    }
    const nested = source.slice(0, 128);
    const proto = Object.create(Array.prototype);
    let inherited, own, setterCalls = 0;
    Object.defineProperty(proto, '18', {
        get() { return inherited; }, set(value) { check(this === source, 'setter receiver'); setterCalls++; inherited = value; }
    });
    Object.setPrototypeOf(source, proto);
    const sort = Array.prototype.sort, push = Array.prototype.push, slice = Array.prototype.slice;
    function poison() { throw new Error('mutable sort machinery'); }
    let calls = 0, hash = 0, conversions = 0;
    function compare(a, b) {
        calls++;
        hash = (hash * 131 + a.id * 13 + b.id) % 1000003;
        if (calls === 1) {
            delete source[18];
            Object.defineProperty(source, '9', {
                configurable: true, get() { return own; }, set(value) { setterCalls++; own = value; }
            });
            source[965] = 'tail';
            Array.prototype.sort = Array.prototype.push = Array.prototype.slice = poison;
            Object.defineProperty(Array.prototype, '0', {configurable: true, get: poison, set: poison});
        }
        const delta = a.rank - b.rank;
        if (calls === 768) {
            sort.call(nested, compareRank);
            collect();
        }
        if ((calls % 127) === 0) return { valueOf() { conversions++; return delta; } };
        return delta === 0 ? NaN : delta;
    }
    compare.call = poison;
    try {
        check(sort.call(source, compare) === source, 'sort identity');
    } finally {
        delete Array.prototype[0];
        Array.prototype.sort = sort; Array.prototype.push = push; Array.prototype.slice = slice;
    }
    check(source.length === 966 && source[965] === 'tail' && !(960 in source), 'captured write length');
    check(!Object.hasOwn(source, '18') && setterCalls === 2, 'live descriptor writeback');
    const seen = new Set();
    for (let i = 0; i < 960; i++) {
        const v = source[i];
        const prev = i === 0 ? null : source[i - 1];
        check(!seen.has(v.id) && (!prev || prev.rank < v.rank || (prev.rank === v.rank && prev.id < v.id)), 'stable permutation');
        seen.add(v.id);
    }
    check(conversions === ((calls / 127) | 0), 'exactly one conversion');
    console.log(calls, hash);
}

function sparse(copy) {
    const source = Array.from({length: 512}, (_, i) => 512 - i);
    delete source[40]; delete source[41]; source[42] = undefined;
    let traps = '';
    const proto = new Proxy({}, {
        has(_, k) { traps += 'h' + k + ';'; return k === '40'; },
        get(_, k) { traps += 'g' + k + ';'; return k === '40' ? 472 : undefined; },
        set(_, k, v, receiver) {
            traps += 's' + k + ';';
            Object.defineProperty(receiver, k, {value: v, writable: true, enumerable: true, configurable: true});
            return true;
        }
    });
    Object.setPrototypeOf(source, proto);
    let calls = 0;
    function compare(a, b) { check(a !== undefined && b !== undefined, 'undefined compared'); calls++; return a - b; }
    const result = (copy ? Array.prototype.toSorted : Array.prototype.sort).call(source, compare);
    check(calls === 509 && result[0] === 1 && result[509] === 512, 'defined values only');
    check(Object.hasOwn(result, 510) && result[510] === undefined && Object.hasOwn(result, 511) === copy, 'holes versus undefined');
    check(traps === (copy ? 'g40;g41;' : 'h40;g40;h41;s40;s41;'), 'sparse trap order: ' + traps);
}

function abrupt() {
    const source = Array.from({length: 512}, (_, i) => 511 - i);
    let calls = 0, conversions = 0;
    const failure = {};
    try {
        source.sort((a, b) => {
            if (++calls !== 300) return a - b;
            source[0] = 'keep';
            return { valueOf() { conversions++; throw failure; } };
        });
        throw new Error('expected conversion to throw');
    } catch (error) { check(error === failure, 'conversion exception identity'); }
    check(calls === 300 && conversions === 1 && source[0] === 'keep' && source[511] === 0, 'no replay or partial writes');
    try { source.toSorted(() => 0n); throw new Error('accepted BigInt'); }
    catch (e) { check(e instanceof TypeError, 'BigInt comparator result'); }
}

// Both merge directions get hot; a side exit must restore the actual boolean
// direction, not the register used only to guard its singleton tag.
function stableSideExits() {
    let seed = 1;
    for (let pass = 0; pass < 3; pass++) {
        const rows = [];
        for (let id = 0; id < 256; id++) {
            seed = (seed * 1664525 + 1013904223) >>> 0;
            rows.push({rank: (seed >>> 20) % 29, id});
        }
        rows.sort((a, b) => a.rank - b.rank);
        for (let i = 1; i < rows.length; i++) {
            const a = rows[i - 1], b = rows[i];
            check(a.rank < b.rank || (a.rank === b.rank && a.id < b.id), 'stable merge after side exit');
        }
    }
}

if (process.argv[2] !== 'trace') {
    stableSideExits();
    runsAndMutations();
    sparse(false); sparse(true);
    abrupt();
}
console.log('sort ok');
