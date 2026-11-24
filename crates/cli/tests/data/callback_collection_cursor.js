function check(ok, message) { if (!ok) throw new Error(message); }
function poison() { throw new Error('public iteration hook'); }
const map = new Map();
const set = new Set();
for (let i = 0; i < 128; i++) {
    map.set(i, i + 1);
    set.add(i);
}
const iterators = [[1].values(), map.keys(), set.keys(), "x"[Symbol.iterator](), "x".matchAll(/x/g)];
const tags = ["Array", "Map", "Set", "String", "RegExp String"];
const protos = iterators.map(it => Object.getPrototypeOf(it));
check(new Set(protos).size === 5, "distinct intrinsic iterator prototypes");
check(Object.getPrototypeOf(new Uint8Array([1]).values()) === protos[0], "shared typed/ordinary array iterator prototype");
function hotFirst(collection) {
    let sum = 0;
    for (let n = 0; n < 180; n++) sum += collection.keys().next().value;
    return sum;
}
const freshMap = new Map([[3, 0]]);
const freshSet = new Set([5]);
check(hotFirst(freshMap) === 540 && hotFirst(freshSet) === 900, "branded next");
const original = protos[1].next;
protos[1].next = function () { return { value: 11, done: false }; };
check(hotFirst(freshMap) === 1980, "traced next must reload an overwritten data slot");
protos[1].next = protos[2].next;
let wrongBrand = false;
try { hotFirst(freshMap); } catch (e) { wrongBrand = e instanceof TypeError; }
check(wrongBrand, "Set iterator next cannot advance a Map iterator");
protos[1].next = original;
for (let i = 0; i < iterators.length; ++i) {
    const it = iterators[i], proto = protos[i];
    check(Object.getPrototypeOf(proto) === Iterator.prototype, "iterator parent");
    const desc = Object.getOwnPropertyDescriptor(proto, "next");
    check(desc.writable && desc.configurable && !desc.enumerable && desc.value.length === 0, "next descriptor");
    check(proto[Symbol.toStringTag] === tags[i] + " Iterator" && it[Symbol.iterator]() === it, "iterator identity/tag");
    let caught;
    try { desc.value.call({}); } catch (e) { caught = e; }
    check(caught instanceof TypeError, "next brand");
    check(delete proto.next && !("next" in it) && it.next === undefined, "deleted next does not fall back to Python");
    Object.defineProperty(proto, "next", {get() { check(this === it, "next getter receiver"); return poison; }, configurable:true});
    check(it.next === poison, "prototype accessor");
    Object.defineProperty(proto, "next", desc);
    Object.defineProperty(it, "next", {value:poison, configurable:true});
    check(it.next === poison && delete it.next && it.next === desc.value, "own shadow");
}
Reflect.set(Object.getPrototypeOf(map.keys()), 'next', poison);
Reflect.set(Object.getPrototypeOf(set.keys()), 'next', poison);
Map.prototype.entries = poison;
Set.prototype.values = poison;
Map.prototype[Symbol.iterator] = poison;
Set.prototype[Symbol.iterator] = poison;

// Start with an inlinable callback and an otherwise plain loop.
let total = 0;
function sum(value, key, owner) { total += value + key; }
for (let r = 0; r < 8; r++) {
    check(map.forEach(sum) === undefined, 'return value');
    set.forEach(sum);
}
check(total === 8 * (128 * 128 + 127 * 128), 'hot callbacks');

const seen = [];
const marker = {};
const tail = {};
function visit(value, key, owner) {
    check(arguments.length === 3 && owner === map, 'map arguments');
    seen.push(key);
    if (key === 16) {
        for (let k = 17; k < 110; k++) owner.delete(k);
        owner.delete(1);
        owner.set(110, marker);
        owner.set(1, 91);
        owner.set(200, 0);
    } else if (key === 110) {
        check(value === marker, 'updated value');
    } else if (key === 200) {
        owner.clear();
        owner.set(undefined, tail);
        owner.set(null, undefined);
        owner.set(marker, null);
    } else if (key === undefined) {
        check(value === tail, 'undefined key');
    } else if (key === null) {
        check(value === undefined, 'undefined value');
    } else if (key === marker) {
        check(value === null, 'object key');
    } else if (key === 1 && seen.length > 2) {
        check(value === 91, 'reinserted key');
    }
}
visit.call = poison;
map.forEach(visit);
const expected = [];
for (let i = 0; i <= 16; i++) expected.push(i);
for (let i = 110; i < 128; i++) expected.push(i);
expected.push(1, 200, undefined, null, marker);
check(seen.length === expected.length, 'map cursor length');
for (let i = 0; i < expected.length; i++) check(seen[i] === expected[i], 'map cursor at ' + i);

let index = 0;
set.forEach((v, k, owner) => {
    check(set === owner && v === k, 'set arguments');
    if (index < 126) check(v === (index < 31 ? index : index + 1), 'set sequence');
    if (v === 30) {
        owner.delete(31);
        owner.delete(0);
        owner.add(0);
        owner.add(200);
    } else if (v === 200) {
        owner.clear();
        owner.add(undefined);
    }
    if (index === 126) check(v === 127, 'original tail');
    if (index === 127) check(v === 0, 'set reinsertion');
    if (index === 128) check(v === 200, 'set addition');
    if (index === 129) check(v === undefined, 'set clear and append');
    index++;
});
check(index === 130, 'set cursor length');

const more = new Set();
for (let i = 0; i < 64; i++) more.add(i);
let outer = 0;
let inner = 0;
let caught;
try {
    more.forEach((v, k, owner) => {
        check(v === outer++, 'outer callback replayed');
        if (v === 22) owner.forEach((x, y, nested) => {
            check(x === inner++ && y === x && nested === owner, 'nested cursor');
        });
        if (v === 42) throw marker;
    });
} catch (error) { caught = error; }
check(caught === marker && outer === 43 && inner === 64, 'throw with live cursor');

const receiver = { calls: 0 };
more.forEach(function(v, k, owner) {
    check(this === receiver && this.calls++ === v && owner === more, 'bound thisArg');
}, receiver);
let trapped = 0;
const proxy = new Proxy(poison, { apply(target, self, args) {
    check(self === receiver && args.length === 3 && args[0] === trapped++, 'proxy callback');
} });
more.forEach(proxy, receiver);
check(trapped === 64 && receiver.calls === 64, 'non-direct fallback');
console.log('collection cursor ok');
