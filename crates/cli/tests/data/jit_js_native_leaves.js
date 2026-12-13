// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: native leaves ok

function check(ok, what) { if (!ok) throw new Error(what); }

function numberLeaves(n, x) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        total += Math.sqrt(x) + Math.sin(0) + Math.cos(0);
        total += Math.floor("2.9") + Math.abs(-x) + Math.trunc("-2.9");
        total += Math.imul(-1, x) + Math.clz32(x) + Math.fround(16777217);
    }
    return total;
}
check(numberLeaves(100, 9) === 1677724800, "Math leaves");
const sqrt = Math.sqrt;
Math.sqrt = () => 50;
check(numberLeaves(20, 9) === 335545900, "changed Math.sqrt");
Math.sqrt = sqrt;

function clz32Sum(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) sum += Math.clz32(i);
    return sum;
}
check(clz32Sum(512) === 12287, "varying clz32 feeds integer arithmetic");

// Unlike sqrt, sin and cos, fractional Math.round takes the numeric leaf.
function roundedSum(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) sum += Math.round(i - 0.5);
    return sum;
}
check(roundedSum(100) === 4950, "halfway cases round towards positive infinity");

function extrema(n, a, b) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const lo = Math.min(5, a, b, 2);
        const hi = Math.max(-5, a, b);
        if (1 / lo === -Infinity && 1 / hi === Infinity) total += 1;
    }
    return total;
}
check(extrema(100, -0, 0) === 100, "variadic Math signed zero");
function coercedExtrema(n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        total += Math.max("8", i % 7, 0) + Math.min("4", i % 4, "6", 8);
    }
    return total;
}
check(coercedExtrema(100) === 950, "variadic primitive coercion");
check(Math.min() === Infinity && Math.max() === -Infinity, "empty Math extrema");
check(Math.min(3, -2, 1, 2) === -2 && Math.max(3, -2, 1, 2) === 3, "integer extrema");
check(Math.sqrt(-1) !== Math.sqrt(-1) && Math.max(0, NaN) !== Math.max(0, NaN), "NaN");
check(1 / Math.sqrt(-0) === -Infinity && 1 / Math.trunc(-0.5) === -Infinity, "signed zero");
check(Math.imul(4294967295, 2) === -2 && Math.clz32() === 32, "modulo ToInt32");

// The divisor lives in a local, not a literal operand. Reusing the compiled loop with a
// different divisor must not reuse the old constant, or lose the sign of an exact remainder.
function remainderMatches(x, divisor, expected) {
    let good = 0;
    for (let i = 0; i < 100; i++) {
        if (Object.is(x % divisor, expected)) good++;
    }
    return good === 100;
}
check(remainderMatches(1025.5, 8, 1.5), "fractional remainder by loaded power of two");
check(remainderMatches(1025.5, 3, 2.5), "divisor changed after tracing");
check(remainderMatches(-(2 ** 60), 8, -0), "negative exact remainder");
check(remainderMatches(Infinity, 8, NaN), "infinite dividend");
check(remainderMatches(-5e-324, 8, -5e-324), "subnormal dividend");

function sqrtSite(n, value) {
    let total = 0;
    for (let i = 0; i < n; i++) total += Math.sqrt(value);
    return total;
}
check(sqrtSite(100, 16) === 400, "hot sqrt");
let conversions = 0;
const numeric = { valueOf() { conversions++; return 25; } };
check(sqrtSite(20, numeric) === 100 && conversions === 20, "coercion executes once");
const throwing = { valueOf() { conversions++; throw new Error("valueOf"); } };
let caught = false;
try { sqrtSite(20, throwing); } catch (e) { caught = true; }
check(caught && conversions === 21, "throwing coercion runs once");

function arrays(n) {
    let good = 0;
    for (let i = 0; i < n; i++) {
        const a = [];
        const empty = a.pop("ignored");
        const zero = a.push();
        const first = a.push(i, undefined, 2, 3);
        const second = a.push(4, 5, 6, 7);
        const last = a.pop();
        const index = a.indexOf(undefined, -999);
        const part = a.slice(-2, undefined, "ignored");
        if (empty === undefined && zero === 0 && first === 4 && second === 8 && last === 7
            && index === 1 && part.join(":") === "5:6") good++;
    }
    return good;
}
check(arrays(100) === 100, "array leaves");
function joinSite(n, separator) {
    let result;
    const items = ["left", undefined, null, "right"];
    for (let i = 0; i < n; i++) result = items.join(separator);
    return result;
}
check(joinSite(100, "-") === "left---right", "array join");
let joins = 0;
const separator = { toString() { joins++; return ":"; } };
check(joinSite(20, separator) === "left:::right" && joins === 20, "join coercion fallback");
const originalJoin = Array.prototype.join;
Array.prototype.join = () => "overridden";
check(joinSite(20, "-") === "overridden", "array prototype mutation");
Array.prototype.join = originalJoin;

function strings(n, text) {
    let good = 0;
    for (let i = 0; i < n; i++) {
        if (text.charCodeAt("1") === 0xd83d && text.codePointAt(1) === 0x1f600
            && text.codePointAt(2) === 0xde00 && text.indexOf("b", 2) === 3
            && text.slice(-3, -1) === "😀" && text.codePointAt(4) === undefined) good++;
    }
    return good;
}
check(strings(100, "a😀b") === 100, "UTF-16 string leaves");
check("😀".charCodeAt(9) !== "😀".charCodeAt(9), "character lookup NaN");
check("😀".slice(1, 2).charCodeAt(0) === 0xde00, "split surrogate");
// Warm the indexed call on four-byte storage first; then vary storage, bounds and
// the position of a surrogate pair underneath the same call site.
function integerUnits(text, start) {
    let sum = 0;
    for (let i = 0; i < 128; i++) {
        const unit = text.charCodeAt(start + i % 4);
        sum += unit === unit ? unit : -1;
    }
    return sum;
}
check(integerUnits("😀bc💩", 2) === 32 * (98 + 99 + 0xd83d + 0xdca9), "several astrals");
check(integerUnits("a😀b", 0) === 32 * (97 + 0xd83d + 0xde00 + 98), "UTF16 units of astral text");
check(integerUnits("\ud800Āz", -1) === 32 * (-1 + 0xd800 + 0x100 + 122), "negative and lone surrogate");
check(integerUnits("x", 0) === 32 * (120 - 3), "Latin-1 and past-end units");
// Dynamic bounds and a varying width/astral position at one loop header.
function scanUnits(text, at, lo, hi) {
    while (at < text.length) {
        const code = text.charCodeAt(at);
        if (code < lo || code > hi) break;
        ++at;
    }
    return at;
}
const run = "0123456789".repeat(12);
for (const marker of ["!", "Ā", "😀", "\ud800"]) {
    const before = run + marker;
    const after = marker + run;
    check(scanUnits(before, 0, 48, 57) === run.length, "stop before marker");
    check(scanUnits(after, marker.length, 48, 57) === after.length, "to end after marker");
    check(scanUnits(after, marker.length, 48, 51) === marker.length + 4, "changed interval");
}
// Each surrogate half is a unit, including immediately before an adjacent astral.
check(scanUnits("😀😀x", 1, 0xdc00, 0xdfff) === 2, "low surrogate");
check(scanUnits("x😀", 1, 0xd800, 0xdbff) === 2, "high surrogate at end");
let prefix = "Ā" + run;
prefix += "8";
const extended = prefix + "x";
check(scanUnits(prefix, 1, 48, 57) === prefix.length, "stable prefix boundary");
check(scanUnits(extended, 1, 48, 57) === prefix.length, "extended backing");

function splitLengths(text, separator) {
    let sum = 0;
    for (let i = 0; i < 100; i++) {
        sum += text.split(separator).length + text.toUpperCase().split(separator).length;
        sum += `${text}:${text}`.length;
    }
    return sum;
}
check(splitLengths("aßa", "a") === 1100, "literal split and case growth");
check(splitLengths("😀ß", "") === 1400, "astral code units and expanded case");
check(splitLengths("", "") === 100, "empty subject and empty separator");
check(splitLengths("", undefined) === 300, "absent separator");
check(splitLengths("a-a", /(-)/) === 1300, "regexp captures are split pieces");
// A primitive split can yield a fresh singleton, but a delimiter that appears
// later changes the number and contents of the pieces.
function splitItems(s, sep) {
    const a = s.split(sep);
    return a.push("mutated") - 1;
}
let pieces = 0;
for (let i = 0; i < 250; ++i) pieces += splitItems(i < 200 ? "a😀b" : "a b", " ");
check(pieces === 300 && splitItems("a😀b", "") === 4, "fresh primitive split across guarded misses and hits");

function splitLiteral(s) {
    let total = 0;
    for (let i = 0; i < 100; i++) {
        const a = s.split(/(,+)/);
        total += a.length;
        a.push("private");
    }
    return total;
}
check(splitLiteral("xx") === 100 && splitLiteral("x,,x") === 300, "fresh split miss then captured hit");
const savedSplit = Object.getOwnPropertyDescriptor(RegExp.prototype, Symbol.split);
Object.defineProperty(RegExp.prototype, Symbol.split, {configurable: true, value() { return [1,2]; }});
check(splitLiteral("xx") === 200, "a split miss must honor a replaced matcher");
if (savedSplit) Object.defineProperty(RegExp.prototype, Symbol.split, savedSplit);
else delete RegExp.prototype[Symbol.split];
const unitDescriptor = Object.getOwnPropertyDescriptor(String.prototype, "charCodeAt");
let reads = 0;
Object.defineProperty(String.prototype, "charCodeAt", { configurable: true, get() {
    ++reads;
    return () => reads < 4 ? 10 : 12;
} });
check(scanUnits(run, 0, 10, 11) === 3 && reads === 4, "observe each overridden lookup exactly once");
Object.defineProperty(String.prototype, "charCodeAt", unitDescriptor);
const charCodeAt = String.prototype.charCodeAt;
String.prototype.charCodeAt = () => 7;
check(strings(20, "a😀b") === 0, "string prototype mutation");
check(integerUnits("a😀b", -1) === 128 * 7, "overridden integer charCodeAt");
String.prototype.charCodeAt = charCodeAt;

function objectLeaves(n, object) {
    let good = 0;
    for (let i = 0; i < n; i++) {
        const own = object.hasOwnProperty("x");
        const key = Object.hasOwn(object, "y");
        const keys = Object.keys(object);
        if (own && key && keys.length === 2 && keys[0] === "x" && keys[1] === "y") good++;
    }
    return good;
}
const object = { x: 1, y: 2 };
check(objectLeaves(100, object) === 100, "object leaves");
const hasOwnProperty = Object.prototype.hasOwnProperty;
Object.prototype.hasOwnProperty = () => false;
check(objectLeaves(20, object) === 0, "object prototype mutation");
Object.prototype.hasOwnProperty = hasOwnProperty;

function collections(n, m, s, key) {
    let good = 0;
    for (let i = 0; i < n; i++) {
        const put = m.set(key, i);
        const present = m.has(key);
        const read = m.get(key, "ignored");
        const added = s.add(key, "ignored");
        const member = s.has(key);
        const removed = s.delete(key);
        const missing = s.delete(key);
        if (put === m && present && read === i && added === s && member && removed && !missing) good++;
    }
    return good;
}
const m = new Map();
const s = new Set();
check(collections(100, m, s, 12) === 100, "Map/Set numeric leaves");
check(collections(100, m, s, "x") === 100, "Map/Set string leaves");
check(collections(100, m, s, NaN) === 100, "Map/Set NaN leaves");
// The queried object changes on each iteration. Equal contents do not imply
// equal keys; only identical references may hit after deletion or reinsertion.
function objectProbes(keys, table, set) {
    let total = 0;
    for (let i = 0; i < 400; ++i) {
        let key = keys[i & 3];
        total += table.get(key) ?? 0;
        if (set.has(key)) total++;
    }
    return total;
}
const objKeys = [{x:1}, {x:1}, [], []];
const objMap = new Map([[objKeys[0], 7], [objKeys[2], 11]]);
const objSet = new Set([objKeys[0], objKeys[2]]);
check(objectProbes(objKeys, objMap, objSet) === 2000, 'mixed reference key probes');
objMap.delete(objKeys[0]); objMap.set(objKeys[1], 20);
objSet.delete(objKeys[2]); objSet.add(objKeys[3]);
check(objectProbes(objKeys, objMap, objSet) === 3300, 'reference mutations');
m.set(-0, 7);
check(m.get(0) === 7 && !m.has(999), "Map key normalization");
check(!s.has(12) && m.get(999) === undefined, "Map/Set misses");
function countHas(keys, set) {
    let n = 0;
    for (let i=0; i<240; i++) if (set.has(keys[i & 3])) n++;
    return n;
}
const initiallyEmpty = new Set();
check(countHas(objKeys, initiallyEmpty) === 0, 'empty membership');
initiallyEmpty.add(objKeys[3]);
check(countHas(objKeys, initiallyEmpty) === 60, 'membership after first insertion');
initiallyEmpty.clear();
check(countHas(objKeys, initiallyEmpty) === 0, 'membership after clear');
function evict(n, m) {
    let good = 0;
    for (let i = 0; i < n; i++) {
        m.delete(m.keys().next().value);
        m.set(i + 1000, i);
        if (m.size === 3 && m.get(i + 1000) === i) good++;
    }
    return good;
}
const lru = new Map([[1, 1], [2, 2], [3, 3]]);
check(evict(100, lru) === 100 && [...lru.keys()].join() === "1097,1098,1099", "Map iterator leaves");
// Neither the iterator nor its result can be dropped when it also feeds another read.
function keepIterator(m) {
    let sum = 0;
    for (let i = 0; i < 100; i++) {
        const it = m.keys();
        const result = it.next();
        if (!result.done) sum += result.value + it.next().value;
    }
    return sum;
}
check(keepIterator(lru) === (1097 + 1098) * 100, "retained iterator and result");
const mapIteratorProto = Object.getPrototypeOf(lru.keys());
const originalNext = mapIteratorProto.next;
let nextCalls = 0;
mapIteratorProto.next = () => { nextCalls++; return { value: -1 }; };
check(evict(20, lru) === 0 && nextCalls === 20 && lru.size === 23, "changed iterator next");
mapIteratorProto.next = Object.getPrototypeOf(s.keys()).next;
let wrongBrand = false;
try { evict(1, lru); } catch (e) { wrongBrand = e instanceof TypeError; }
check(wrongBrand && lru.size === 23, "Set iterator next rejects a Map iterator");
mapIteratorProto.next = originalNext;
function cursors(round) {
    const m = new Map();
    for (let i = 0; i < 40; i++) m.set(i, i);
    const it = m.keys();
    const seen = [it.next().value];
    for (let i = 0; i < 30; i++) m.delete(i);
    seen.push(it.next().value, m.keys().next().value);
    m.delete(31);
    seen.push(it.next().value);
    m.set(30, round);
    seen.push(m.get(30), m.size, m.keys().next().value);
    m.clear();
    m.set(5, 5);
    seen.push(it.next().value, m.keys().next().value, it.next().done);
    return seen.join();
}
for (let r = 0; r < 20; r++) {
    check(cursors(r) === `0,30,30,32,${r},9,30,5,5,true`, "Map cursors across holes, compaction and clear");
}
const replacement = {
    get() { return -1; },
    set() { return this; },
    has() { return true; }
};
check(collections(20, replacement, s, 12) === 0, "same-named non-native methods");
console.log("native leaves ok");
