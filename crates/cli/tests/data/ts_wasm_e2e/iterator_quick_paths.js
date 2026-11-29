// RUN: %tiers %s
// for…of, spread and destructuring of a Map, a Set and a builtin iterator skip the
// `@@iterator` lookup and call while the builtins are untouched; each patch below must be
// seen at once, and restoring the builtins must return to the original behavior.

const map = new Map([["a", 1], ["b", 2]]);
const set = new Set([3, 4]);
function probe() {
    const out = [];
    for (const [k, v] of map) out.push(k + v);
    for (const v of set) out.push(v);
    for (const v of map.values()) out.push(v);
    const [first] = set;
    out.push(first, [...map.keys()].join(""), [...set].join(""), [...set.entries()].length);
    return out.join(",");
}
const warm = () => { let last; for (let i = 0; i < 20; i++) last = probe(); return last; };

// STDOUT: a1,b2,3,4,1,2,3,ab,34,2
console.log(warm());

const mapIterator = map[Symbol.iterator];
Map.prototype[Symbol.iterator] = function* () { yield ["m", 0]; };
// STDOUT: m0,3,4,1,2,3,ab,34,2
console.log(warm());
Map.prototype[Symbol.iterator] = mapIterator;

const own = new Set([1]);
own[Symbol.iterator] = function* () { yield "own"; };
class Sub extends Set { *[Symbol.iterator]() { yield "sub"; } }
const sub = new Sub([1]);
// STDOUT: own sub sub
console.log([...own].join(), [...sub].join(), (() => { for (const v of sub) return v; })());

const setIteratorProto = Object.getPrototypeOf(set.values());
const next = setIteratorProto.next;
setIteratorProto.next = function () { return { done: true }; };
// STDOUT: a1,b2,1,2,,ab,,0
console.log(warm());
Object.defineProperty(setIteratorProto, "next", {
    configurable: true,
    get() { return function () { return { done: true }; }; },
});
// STDOUT: a1,b2,1,2,,ab,,0
console.log(warm());
Object.defineProperty(setIteratorProto, "next", { value: next, writable: true, configurable: true });
// STDOUT: a1,b2,3,4,1,2,3,ab,34,2
console.log(warm());

const mapIteratorProto = Object.getPrototypeOf(map.values());
mapIteratorProto[Symbol.iterator] = function () { return [9][Symbol.iterator](); };
// STDOUT: a1,b2,3,4,9,3,9,34,2
console.log(warm());
delete mapIteratorProto[Symbol.iterator];
const iteratorProto = Object.getPrototypeOf(mapIteratorProto);
const self = iteratorProto[Symbol.iterator];
iteratorProto[Symbol.iterator] = function () { return ["i"][Symbol.iterator](); };
// STDOUT: a1,b2,3,4,i,3,i,34,1
console.log(warm());
iteratorProto[Symbol.iterator] = self;
Object.setPrototypeOf(mapIteratorProto, Object.prototype);
try { for (const v of map.values()) console.log(v); } catch (e) {
    // STDOUT: TypeError
    console.log(e.constructor.name);
}
Object.setPrototypeOf(mapIteratorProto, iteratorProto);
// STDOUT: a1,b2,3,4,1,2,3,ab,34,2
console.log(warm());

class Bag {
    items = [5, 6];
    [Symbol.iterator]() { return this.items[Symbol.iterator](); }
}
class Lazy {
    get [Symbol.iterator]() { const self = this; return function* () { yield self === this; }; }
}
const bag = new Bag();
// STDOUT: 5,6 5 true true
console.log([...bag].join(), (() => { for (const v of bag) return v; })(), [...new Lazy()][0],
    bag[Symbol.iterator]().next().value === 5);
