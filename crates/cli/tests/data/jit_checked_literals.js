// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s

// Bun's output for frozen and described sources, symbol ordering, deletes, weak probes, -0 and closes.

const source = { skip: 100, a: 2, b: 3 };
const sym = Symbol('payload');
let reads = 0;
const observable = { skip: 100, get a() { reads++; return 4; }, [sym]: 7, b: 3 };
Object.defineProperty(observable, 'hidden', {value: true, enumerable: false});
function copies(src, key) {
    const { skip, ...rest } = src;
    const copy = { ...rest, [key]: rest.a };
    return copy.b + copy[key];
}
class Box {
    #value;
    constructor(n) { this.#value = n; }
    inc(n) { return this.#value = this.#value + n; }
}
const box = new Box(0);
let total = 0;
for (let i = 0; i < 150; i++) {
    total += copies(i < 100 ? source : observable, i % 2 ? 'computed' : sym);
    box.inc(Math.round(i / 2));
}
const {a, ...rest} = observable;
// STDOUT: 850 5625 51 7 skip,b
console.log(total, box.inc(0), reads, rest[sym], Object.keys(rest).join(','));
const tag = Symbol('tag'), brand = Symbol('brand');
const frozen = Object.freeze({ z: 1, y: 2, [tag]: 3, x: 4 });
const branded = { q: 1, r: 2 };
Object.defineProperty(branded, brand, { value: 9, enumerable: false });
Object.defineProperty(branded, 'secret', { value: 8, enumerable: false });
const seen = new WeakMap([[frozen, 5]]), marks = new WeakSet([branded]);
let summary = '', weak = 0, rounded = 0, closes = 0;
for (let i = 0; i < 150; i++) {
    const { y, ...others } = i & 1 ? frozen : branded;
    const merged = { first: 0, ...(i & 1 ? frozen : branded), last: i };
    const scratch = { a: 1, b: 2, c: i };
    delete scratch.b;
    weak += (seen.get(i & 1 ? frozen : branded) ?? 1) + seen.has(frozen) + marks.has(branded);
    rounded += Math.round((i - 75) / 2) + (Object.is(Math.round(-0.25), -0) ? 1 : 0);
    for (const v of [1, 2, 3]) { if (v === 2) { closes += v; break; } }
    if (i === 148 || i === 149) {
        summary += Reflect.ownKeys(others).map(String).join(',') + '|' + Reflect.ownKeys(merged).map(String).join(',')
            + '|' + Object.keys(scratch).join(',') + '|' + (others[tag] ?? '-') + ';';
    }
}
// STDOUT: q,r|first,q,r,last|a,c|-;z,x,Symbol(tag)|first,z,y,x,last,Symbol(tag)|a,c|3; 750 150 300
console.log(summary, weak, rounded, closes);
