// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_js_inline_intrinsics.js.out

function check(ok, why) { if (!ok) throw Error(why); }
function copy(o, key, value) {
    const { skip, ...rest } = o;
    return { ...rest, [key]: value };
}
// Like the catalog's spread literals, this has no separate computed-key coercion
// bytecode between the calls. Keep all three checked intrinsics in one inline frame.
function copyNamed(source, b) {
    const { skip, ...rest } = source;
    return { ...rest, b };
}
function namedLoop(source) {
    let sum = 0;
    for (let i = 0; i < 500; ++i) {
        const out = copyNamed(source, i);
        sum += out.a + out.b;
    }
    return sum;
}
function testCopy() {
    const src = Object.freeze({ skip: true, a: 3 });
    check(namedLoop(src) === 126250, 'inline literal');
    for (let i = 0; i < 500; ++i) {
        const out = copy(src, 'b', i);
        check(out.a === 3 && out.b === i && !('skip' in out), 'plain copy');
    }
    let calls = 0;
    const frozen = Object.freeze({ get skip() { ++calls; return 1; }, a: 3 });
    const unfrozen = copy(frozen, 'b', 5);
    // The destructuring load reads skip once; rest must never read it again.
    unfrozen.a = 4;
    check(calls === 1 && frozen.a === 3 && unfrozen.a === 4, 'frozen excluded accessor');
    calls = 0;
    const sym = Symbol('sym');
    const complex = { get a() { ++calls; delete this.b; return 5; }, b: 8, [sym]: 9 };
    const result = copy(complex, { toString() { ++calls; return 'computed'; } }, 12);
    check(result[sym] === 9 && result.a === 5 && !('b' in result) && calls === 2 && result.computed === 12, 'replay');
}
class Box {
    #value;
    constructor(a = 7) { this.#value = a; this.original = arguments; }
    set(v) { this.#value = v; return this.#value; }
}
function make(i) { return new Box(i, i + 1); }
function testNew() {
    let prior;
    for (let i = 0; i < 500; ++i) {
        const box = make(i);
        check(box.set(-i) === -i && box.original.length === 2 && box.original[1] === i + 1, 'bound inputs');
        check(box.original !== prior, 'fresh arguments');
        prior = box.original;
    }
    check(new Box().original.length === 0 && new Box(1, 2, 3, 4).original[3] === 4, 'arity');
    let threw = false;
    try { Box.prototype.set.call({}, 1); } catch (_) { threw = true; }
    check(threw, 'brand');
}
function nearest(x) { return Math.round(x); }
function lookup(m, x) { return m.get(x); }
function field(o, k) { return Reflect.get(o, k); }
function testLeaves() {
    const m = new Map(); m.set(NaN, 19);
    const object = { a: 4 };
    for (let i = 0; i < 500; ++i) {
        check(nearest(i + 0.6) === i + 1 && lookup(m, NaN) === 19 && field(object, 'z') === undefined, 'leaves');
    }
    let calls = 0;
    Object.defineProperty(Object.prototype, 'z', { configurable: true, get() { ++calls; return 8; } });
    try { check(field(object, 'z') === 8 && calls === 1, 'inherited getter'); }
    finally { delete Object.prototype.z; }
    check(nearest(0.49999999999999994) === 0 && Object.is(nearest(-0.5), -0), 'ties');
    check(nearest({ valueOf() { ++calls; return -1.5; } }) === -1 && calls === 2, 'coercion');
}
testCopy(); testNew(); testLeaves(); console.log('inline intrinsics ok');
