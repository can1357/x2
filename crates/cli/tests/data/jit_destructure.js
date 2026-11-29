// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_destructure_js.out

// Array destructuring, `for … of`, spreads and `for … in` in hot loops, then with
// `Array.prototype[Symbol.iterator]` replaced and restored: every tier prints the same as node.
const N = 3000;

function literalSwap() {
    let a = 0;
    let b = 1;
    for (let i = 0; i < N; i++) {
        [a, b] = [b, (a + b) % 1000003];
    }
    return a;
}

function arrayVariable() {
    let s = 0;
    for (let i = 0; i < N; i++) {
        const pair = [i, i * 2];
        const [x, y] = pair;
        s = (s + x + y) % 1000003;
    }
    return s;
}

function patterns() {
    let a = 1, b = 2, c = 3, s = 0;
    const o = { x: 0, y: 0 };
    for (let i = 0; i < N; i++) {
        [a, [b, c]] = [b, [c, (a + b) % 1009]];
        const [x, , y] = [c, a, b];
        const [h, ...rest] = [i, a, b];
        const [p = 5, q = 6, r] = [i % 2 ? undefined : i];
        [o.x, o["y"]] = [x, y];
        s = (s + x + y + h + rest.length + rest[1] + p + q + (r === undefined ? 1 : 0) + o.x + o.y) % 1000003;
    }
    return [a, b, c, s];
}

function iterate() {
    const arr = [];
    for (let i = 0; i < 50; i++) arr.push(i);
    const text = "ab\u{1F600}c";
    const map = new Map([[1, "one"], [2, "two"]]);
    const set = new Set([3, 4, 5]);
    const object = { k: 1, l: 2, m: 3 };
    let s = 0, chars = "", keys = "";
    for (let i = 0; i < 200; i++) {
        for (const v of arr) s = (s + v) % 1000003;
        for (const ch of text) chars = i === 0 ? chars + ch : chars;
        for (const [k, v] of map) s = (s + k + v.length) % 1000003;
        for (const v of set) s = (s + v) % 1000003;
        for (const k in object) keys = i === 0 ? keys + k : keys;
        for (const k in arr) s = (s + Number(k)) % 1000003;
        const spread = [...arr, i, ..."xy"];
        s = (s + spread.length + spread[50]) % 1000003;
    }
    return [s, chars, keys];
}

function holes() {
    const sparse = [1, , 3];
    let seen = "";
    for (const v of sparse) seen += String(v) + ";";
    const [x, y, z] = sparse;
    return seen + [x, y, z].join(",");
}

console.log(literalSwap());
console.log(arrayVariable());
console.log(patterns().join(" "));
console.log(iterate().join(" "));
console.log(holes());

Array.prototype[1] = "proto";
console.log(holes());
delete Array.prototype[1];

const original = Array.prototype[Symbol.iterator];
let calls = 0;
Array.prototype[Symbol.iterator] = function* () {
    calls++;
    yield "patched";
    yield* original.call(this);
};
console.log(literalSwap(), arrayVariable(), calls > 0);
const [first, second] = [1, 2];
console.log(first, second, [...[7, 8]].join(","));
let looped = "";
for (const v of [9]) looped += v;
console.log(looped);
Array.prototype[Symbol.iterator] = original;
calls = 0;
console.log(literalSwap(), arrayVariable(), patterns().join(" "), calls);

function checkIterator(ok, message) {
    if (!ok) throw new Error(message);
}

// Warm the acquisition sites before replacing an existing data value (not its key).
const arrayIterProto = Object.getPrototypeOf([].values());
const arrayNext = arrayIterProto.next;
function acquire(arr) {
    const [first] = arr;
    const [literal] = [1];
    const spread = [...arr];
    let total = 0;
    for (const n of arr) total += n;
    return (first || 0) + (literal || 0) + spread.length + total;
}
function runAcquisitions(want) {
    for (let i = 0; i < 120; i++) checkIterator(acquire([2]) === want, "stale array acquisition");
}
runAcquisitions(6);
arrayIterProto.next = function () { return {done: true}; };
runAcquisitions(0);
checkIterator(Uint8Array.from(new Uint8Array(2)).length === 0 &&
    new Uint8Array([1, 2]).length === 0, "typed array iterator shortcut");
arrayIterProto.next = arrayNext;

let gets = 0, callsToNext = 0, receiver;
Object.defineProperty(arrayIterProto, "next", {
    configurable: true,
    get() {
        gets++;
        receiver = this;
        return function () {
            checkIterator(this === receiver, "next this");
            callsToNext++;
            return arrayNext.call(this);
        };
    }
});
const from = Array.from([4, 5, 6], (value, index) => {
    if (index === 0) Object.defineProperty(arrayIterProto, "next", {
        configurable: true, writable: true, value() { throw new Error("late next lookup"); }
    });
    return value;
});
checkIterator(from.join() === "4,5,6" && gets === 1 && callsToNext === 4 &&
    Object.getPrototypeOf(receiver) === arrayIterProto, "cached next getter");
const textProto = Object.getPrototypeOf(""[Symbol.iterator]());
const textNext = textProto.next;
textProto.next = function () { return {done: true}; };
checkIterator([..."ab"].length === 0, "string next");
textProto.next = textNext;

delete arrayIterProto.next;
let failed = false;
try { const [x] = [3]; } catch (e) { failed = e instanceof TypeError; }
checkIterator(failed, "deleted next");
Object.defineProperty(arrayIterProto, "next", {value: arrayNext, configurable: true, writable: true});

// Neither a literal nor a dynamic binding may skip a late inherited return.
let closed = 0;
function installReturn() {
    Iterator.prototype.return = function () {
        checkIterator(Object.getPrototypeOf(this) === arrayIterProto, "close receiver");
        closed++;
        return {};
    };
    return 1;
}
const [lateDefault = installReturn()] = [undefined];
function closeBinding(array) { const [first] = array; return first; }
checkIterator(lateDefault === 1 && closed === 1 && closeBinding([9]) === 9 && closed === 2, "array close");
delete Iterator.prototype.return;
const sentinel = {};
let caught;
try {
    Array.from([5, 6], () => {
        Iterator.prototype.return = function () {
            checkIterator(arrayNext.call(this).value === 6, "close cursor index");
            closed++;
            return {};
        };
        throw sentinel;
    });
} catch (e) { caught = e; }
checkIterator(caught === sentinel && closed === 3, "callback installed return");
delete Iterator.prototype.return;

const collection = new Map();
const members = new Set();
for (let k = 0; k < 128; k++) { collection.set(k, k); members.add(k); }
function checkInternalWalk(collection) {
    const cursor = collection.keys();
    const proto = Object.getPrototypeOf(cursor);
    const next = proto.next;
    let observed = 0;
    Object.defineProperty(proto, "next", {
        configurable: true, get() {
            observed++;
            checkIterator(this === cursor, "collection getter receiver");
            return function () { return {done: true}; };
        }
    });
    let count = 0;
    collection.forEach((v, k, c) => {
        checkIterator(c === collection && k === v, "forEach callback");
        count++;
    });
    checkIterator(count === 128 && observed === 0, "forEach used public next");
    checkIterator([...cursor].length === 0 && observed === 1, "collection iterator bypassed next");
    Object.defineProperty(proto, "next", {value: next, configurable: true, writable: true});
}
checkInternalWalk(collection);
checkInternalWalk(members);

const redirected = collection.keys();
const mapParent = Object.getPrototypeOf(redirected);
mapParent[Symbol.iterator] = function () {
    checkIterator(this === redirected, "iterator method receiver");
    return [42].values();
};
checkIterator([...redirected].join() === "42", "overridden iterator identity");
delete mapParent[Symbol.iterator];

// Delete the own next so acquisition must read the inherited accessor with the actual
// receiver. A generator delegate caches that result across suspension as well.
const mapNext = mapParent.next;
delete mapParent.next;
let delegatedGets = 0;
Object.defineProperty(Iterator.prototype, "next", {configurable: true, get() {
    delegatedGets++;
    checkIterator(this === redirected, "inherited next receiver");
    return mapNext;
}});
function* forward(source) { yield* source; }
const delegate = forward(redirected);
checkIterator(delegate.next().value === 0, "open delegate");
delete Iterator.prototype.next;
checkIterator(delegate.next().value === 1 && delegatedGets === 1, "cached delegate next");
Object.defineProperty(mapParent, "next", {value: mapNext, configurable: true, writable: true});

const bound = collection.keys();
let boundCount = 0;
for (const k of bound) {
    if (!boundCount) Object.getPrototypeOf(bound).next = function () { throw new Error("reacquired next"); };
    boundCount++;
}
checkIterator(boundCount === collection.size, "mutation after native acquisition");
