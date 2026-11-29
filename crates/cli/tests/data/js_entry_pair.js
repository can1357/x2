// RUN: --jit=off --baseline=off --driver=match --step-reenter %s
// RUN: --jit=off --baseline=off --no-quicken %s
// STDOUT: js_entry_pair.out
function check(ok, why) { if (!ok) throw new Error(why); }
function collect(rows, after) {
    let result = '';
    for (const [a, b] of rows) {
        result += `${a}:${b};`;
        if (after) after(a, b);
    }
    return result;
}
const map = new Map();
const set = new Set();
let expected = '', same = '';
for (let i = 0; i < 48; ++i) {
    map.set(i, 100 + i); set.add(i);
    expected += `${i}:${100 + i};`; same += `${i}:${i};`;
}
check(collect(map) === expected, 'default map');
check(collect(map.entries()) === expected, 'map entries');
check(collect(set.entries()) === same, 'set entries');
const changed = new Map([[1, 10], [2, 20], [3, 30], [4, 40]]);
check(collect(changed, k => {
    if (k === 1) { changed.delete(2); changed.set(4, 41); changed.set(5, 50); }
    if (k === 4) { changed.clear(); changed.set(6, 60); }
}) === '1:10;3:30;4:41;6:60;', 'mutation');
const it = changed.entries();
for (let [a, b] of it) { check(a === 6 && b === 60, 'early exit'); break; }
check(it.next().done, 'resumed at end'); changed.set(7, 70);
check(it.next().done, 'sticky exhaustion');

// Replace the *inner* @@iterator in the body of an already-hot outer loop. Its getter,
// cached next and dynamic return must all observe the real fresh row/iterator.
const key = Symbol.iterator;
const saved = Object.getOwnPropertyDescriptor(Array.prototype, key);
const small = new Map([[1, 2], [3, 4], [5, 6]]);
let log = '';
let result;
try {
    result = collect(small, a => {
        if (a !== 1) return;
        Object.defineProperty(Array.prototype, key, { configurable: true, get() {
            log += 'i';
            return function () {
                let n = 1; const row = this;
                return {
                    get next() { log += 'n'; return () => ({done:false, value:row[n--]}); },
                    get return() { log += 'r'; return () => { log += 'c'; return {}; }; }
                };
            };
        } });
    });
} finally { Object.defineProperty(Array.prototype, key, saved); }
check(result === '1:2;4:3;6:5;' && log === 'inrcinrc', 'patched array ' + result + '/' + log);

// An unmodified @@iterator is not enough: a late inherited return on the inner
// iterator must still be called. Break closes the actual outer collection iterator.
function closeBoth(rows) {
    let n = 0;
    for (const [a, b] of rows) {
        if (++n === 1) Object.defineProperty(Object.prototype, 'return', {
            configurable: true, get() {
                log += this === rows ? 'O' : 'I';
                return function () { log += 'c'; return {}; };
            }
        });
        if (n === 3) break;
    }
}
log = '';
try { closeBoth(map.entries()); } finally { delete Object.prototype.return; }
check(log === 'IcIcOc', 'inner then outer close: ' + log);

// Too few elements sets the inner iterator record's done bit, even when a
// return getter exists. Neither inner nor outer is closed on observed exhaustion.
log = '';
try {
    Object.defineProperty(Object.prototype, 'return', {
        configurable: true, get() { log += 'r'; return () => ({}); }
    });
    check(collect([['short']]) === 'short:undefined;', 'short row');
} finally { delete Object.prototype.return; }
check(log === '', 'looked up return on an exhausted iterator');

// Acquisition remains an ordinary call. An outer iterator getter is evaluated once;
// replacing next during the first step does not change the cached method.
let gets = 0, steps = 0;
const alternate = { entries() { return { [key]() {
    return { get next() {
        ++gets;
        return function () {
            if (steps === 0) Object.defineProperty(this, 'next', {
                value() { throw new Error('re-read next'); }
            });
            return steps++ < 2 ? {done:false, value:[3, 7]} : {done:true};
        };
    } };
} }; } };
check(collect(alternate.entries()) === '3:7;3:7;' && gets === 1 && steps === 3, 'captured outer next');

// A values iterator yields arbitrary iterables, not builtin entry arrays.
const custom = { [key]() { let n = 0; return {
    next() { return {done:false, value:++n}; },
    return() { log += 'x'; return {}; }
}; } };
log = '';
check(collect(new Set([custom])) === '1:2;' && log === 'x', 'custom value');
check(collect([[, 9]]) === 'undefined:9;', 'hole');

const fail = {};
const missing = new Map([[1, undefined]]);
function abrupt(rows, store) {
    let calls = 0, value;
    const target = { set field(x) { throw fail; } };
    try {
        Object.prototype.return = function () { ++calls; return {}; };
        if (store) { for ([value, target.field] of rows) throw 'unexpected body'; }
        else { for (const [a, b = (() => { throw fail; })()] of rows) throw 'unexpected body'; }
    } catch (e) { check(e === fail, 'exception identity'); }
    finally { delete Object.prototype.return; }
    check(calls === 2, 'abrupt close count ' + calls);
}
abrupt(missing.entries(), false); abrupt(missing.entries(), true);
console.log('entry pairs ok');
