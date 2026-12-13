// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: counters ok

// Counter idioms whose keys miss, then hit, then miss again: on a Map (`?? 0`, `|| 0`,
// `has ? get + 1 : 1`) and on plain and null-prototype objects (`|| 0`, `?? 0`), each one step
// for hit and miss alike. The edge cases leave the step to the interpreter: counts that are
// not ints, a count at the int range's end, keys the prototype chain holds, accessors,
// non-extensible objects, numeric keys, Map subclasses and a replaced `Map.prototype.set`.
function check(ok, what) { if (!ok) throw new Error(what); }

// Keys that miss (the first quarter's are new), then mostly hit, then miss again.
function keys(n) {
    const out = [];
    let s = 7;
    for (let i = 0; i < n; i++) {
        s = (s * 1103515245 + 12345) % 2147483648;
        const fresh = i < n / 4 || i > n - n / 8;
        out.push('k' + (fresh ? i : s % 300));
    }
    return out;
}
const words = keys(6000);

function digest(entries) {
    let h = 0;
    for (const [k, v] of entries) {
        for (let i = 0; i < k.length; i++) h = (h * 31 + k.charCodeAt(i)) % 1000000007;
        h = (h * 31 + v) % 1000000007;
    }
    return h;
}
// The reference: an ordinary loop with a branch the step does not fuse.
function reference(list) {
    const m = new Map();
    for (const k of list) {
        const old = m.get(k);
        if (old === undefined) m.set(k, 1); else m.set(k, old + 1);
    }
    return digest(m);
}
const expected = reference(words);

function mapNullish(list) {
    const m = new Map();
    for (const k of list) m.set(k, (m.get(k) ?? 0) + 1);
    return digest(m);
}
function mapOr(list) {
    const m = new Map();
    for (const k of list) m.set(k, (m.get(k) || 0) + 1);
    return digest(m);
}
function mapHas(list) {
    const m = new Map();
    for (const k of list) m.set(k, m.has(k) ? m.get(k) + 1 : 1);
    return digest(m);
}
function objectOr(list) {
    const o = {};
    for (const k of list) o[k] = (o[k] || 0) + 1;
    return digest(Object.entries(o));
}
function objectNullish(list) {
    const o = Object.create(null);
    for (const k of list) o[k] = (o[k] ?? 0) + 1;
    return digest(Object.entries(o));
}
for (const count of [mapNullish, mapOr, mapHas, objectOr, objectNullish]) {
    check(count(words) === expected, count.name);
}

// Values that are not int counts: the interpreter's arithmetic (string concatenation, float
// sums, `null ?? 0`, `|| 0` of a falsy non-number).
function mixedValues(rounds) {
    const m = new Map([['s', 'x'], ['f', 0.5], ['n', null], ['z', ''], ['b', true]]);
    const o = { s: 'x', f: 0.5, n: null, z: '', b: true };
    for (let r = 0; r < rounds; r++) {
        for (const k of ['s', 'f', 'n', 'z', 'b', 'i']) {
            m.set(k, (m.get(k) ?? 0) + 1);
            o[k] = (o[k] || 0) + 1;
        }
    }
    return JSON.stringify([...m]) + JSON.stringify(o);
}
check(mixedValues(40) === '[["s","x1111111111111111111111111111111111111111"],["f",40.5],["n",40],["z","1111111111111111111111111111111111111111"],["b",41],["i",40]]'
    + '{"s":"x1111111111111111111111111111111111111111","f":40.5,"n":40,"z":40,"b":41,"i":40}', 'mixed values');

// A count crossing the int range's end becomes a float, as the interpreter's addition makes it.
function large(rounds) {
    const start = 2 ** 46 - 20;
    const m = new Map([['a', start]]);
    const o = { a: start };
    for (let r = 0; r < rounds; r++) {
        m.set('a', (m.get('a') ?? 0) + 1);
        o['a'] = (o['a'] || 0) + 1;
    }
    return [m.get('a') - start, o.a - start];
}
check(large(40).join() === '40,40', 'large counts');

// Keys the prototype chain holds, inherited data, accessors and non-extensible objects.
function inherited(rounds) {
    const proto = { shared: 10 };
    const child = Object.create(proto);
    const plain = {};
    const getter = { get g() { return 5; }, set g(v) { this.seen = v; } };
    const frozen = Object.freeze({ f: 1 });
    const sealed = Object.preventExtensions({ p: 1 });
    for (let r = 0; r < rounds; r++) {
        for (const k of ['shared', 'own', 'toString', 'constructor']) {
            child[k] = (child[k] || 0) + 1;
        }
        plain.__proto__ = (plain.__proto__ || 0) + 1;
        getter.g = (getter.g || 0) + 1;
        try { frozen.f = (frozen.f || 0) + 1; } catch { }
        try { sealed.q = (sealed.q || 0) + 1; } catch { }
        sealed.p = (sealed.p || 0) + 1;
    }
    return [child.shared, child.own, typeof child.toString, typeof child.constructor,
        Object.getPrototypeOf(plain) === Object.prototype, getter.seen, frozen.f, sealed.q, sealed.p].join();
}
check(inherited(40) === '50,40,string,string,true,6,1,,41', 'inherited and exotic');

// Numeric keys on objects (stored by name) and numbers that are one Map key.
function numeric(rounds) {
    const o = {}, m = new Map();
    for (let r = 0; r < rounds; r++) {
        for (const k of [1, '1', 2.5, -0, 0, 1.0]) {
            o[k] = (o[k] || 0) + 1;
            m.set(k, (m.get(k) ?? 0) + 1);
        }
    }
    return JSON.stringify(o) + JSON.stringify([...m]);
}
check(numeric(30) === '{"0":60,"1":90,"2.5":30}[[1,60],["1",30],[2.5,30],[0,60]]', 'numeric keys');

// A Map subclass's own get/set, and Map.prototype.set replaced mid-loop.
function overridden(rounds) {
    class Logged extends Map {
        set(k, v) { this.writes = (this.writes || 0) + 1; return super.set(k, v); }
    }
    const logged = new Logged();
    const plain = new Map();
    const original = Map.prototype.set;
    let replaced = 0;
    for (let r = 0; r < rounds; r++) {
        if (r === rounds - 5) Map.prototype.set = function (k, v) { replaced++; return original.call(this, k, v * 2); };
        for (const k of ['a', 'b']) {
            logged.set(k, (logged.get(k) ?? 0) + 1);
            plain.set(k, (plain.get(k) ?? 0) + 1);
        }
    }
    Map.prototype.set = original;
    return [logged.writes, logged.get('a'), plain.get('a'), replaced].join();
}
check(overridden(40) === '80,1182,1182,20', 'overridden set');

console.log('counters ok');
