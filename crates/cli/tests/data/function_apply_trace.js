// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

function check(ok, message) { if (!ok) throw new Error(message); }
function add(a, b, c) { return a + b * 10 + (c === undefined ? 0 : c * 100); }
function withoutArgs(a, b) { return a === undefined && b === undefined; }
function capture() { 'use strict'; return arguments; }
function strictThis() { 'use strict'; return this; }
const holder = { n: 9, add(a) { return this.n + a; } };
const arrow = () => 21;

function functionLoop(source) {
    let n = 0;
    for (let i = 0; i < 30; i++) n += add.apply(null, source);
    return n;
}
function reflectLoop(source) {
    let n = 0;
    for (let i = 0; i < 30; i++) n += Reflect.apply(add, null, source);
    return n;
}
const dense = [2, 4, 8];
const args = capture(2, 4, 8);
const view = new Uint16Array([2, 4, 8]);
for (const source of [dense, args, view]) {
    check(functionLoop(source) === 842 * 30, 'Function.apply argument order');
    check(reflectLoop(source) === 842 * 30, 'Reflect.apply argument order');
}
function mutate(source) {
    let total = 0;
    for (let i = 0; i < 40; i++) {
        total += add.apply(null, source);
        if (i === 17) { source[0] = 3; source.length = 2; }
    }
    return total;
}
check(mutate([2, 4, 8]) === 18 * 842 + 22 * 43, 'length and item changes leave a packed trace');

dense[0] = 3;
check(functionLoop(dense) === 843 * 30 && reflectLoop(dense) === 843 * 30, 'reload changed item of unchanged length');
args.length = 2;
args[1] = 5;
check(functionLoop(args) === 52 * 30 && reflectLoop(args) === 52 * 30, 'materialized arguments use their new properties');
view[0] = 3;
check(functionLoop(view) === 843 * 30 && reflectLoop(view) === 843 * 30, 'reload typed elements');
Object.defineProperty(view, 'length', { get() { return 2; } });
check(functionLoop(view) === 43 * 30 && reflectLoop(view) === 43 * 30, 'typed-array length override');
const resize = new ArrayBuffer(8, {maxByteLength: 16});
const fixed = new Uint16Array(resize, 2, 3);
fixed.set([2, 4, 8]);
check(functionLoop(fixed) === 842 * 30, 'fixed length resizable view');
resize.resize(2);
check(Number.isNaN(functionLoop(fixed)) && Number.isNaN(reflectLoop(fixed)), 'out-of-bounds view supplies no arguments');

let reads = '';
const withGetters = {
    get length() { reads += 'l'; return 2; },
    get 0() { reads += '0'; return 2; },
    get 1() { reads += '1'; return 4; },
    [Symbol.iterator]() { throw new Error('apply must not iterate'); },
};
const hole = [2,,8];
Object.setPrototypeOf(hole, Object.create(Array.prototype, {1:{get() { reads += 'h'; return 4; }}}));
const proxied = new Proxy(dense, {get(target, key) { reads += String(key); return target[key]; }});
check(functionLoop(withGetters) === 42 * 30 && reflectLoop(withGetters) === 42 * 30 && reads === 'l01'.repeat(60), 'array-like gets length and indices in order');
reads = '';
check(functionLoop(hole) === 842 * 30 && reflectLoop(hole) === 842 * 30 && reads === 'h'.repeat(60), 'holes observe the prototype');
reads = '';
check(functionLoop(proxied) === 843 * 30 && reflectLoop(proxied) === 843 * 30 && reads === 'length012'.repeat(60), 'proxies observe each access');

const bound = holder.add.bind(holder, 4);
function receivers() {
    let ok = 0;
    for (let i = 0; i < 30; i++) {
        ok += Number(withoutArgs.apply(null) && withoutArgs.apply(null, null) && withoutArgs.apply(null, undefined));
        ok += Number(strictThis.apply(i, []) === i && Reflect.apply(strictThis, null, []) === null);
        ok += Number(holder.add.apply({n: i}, [2]) === i + 2 && Reflect.apply(holder.add, holder, [2]) === 11);
        ok += Number(arrow.apply(holder, []) === 21 && bound.apply({n: -1}, []) === 13);
    }
    return ok;
}
check(receivers() === 120, 'nullish and explicit receivers, methods, arrows, bound functions');

function natives() {
    const source = [0, 7, 4];
    const dest = [0, 0, 0];
    let max = 0, count = 0, contents = 0, letters = '';
    for (let i = 0; i < 30; i++) {
        source[0] = i;
        max += Math.max.apply(null, source);
        letters += String.fromCharCode.apply(undefined, [65 + i % 3]);
        dest.length = 0;
        count += Array.prototype.push.apply(dest, source);
        contents += dest[0] + dest[1] + dest[2];
    }
    return max === 463 && count === 90 && contents === 765 && letters === 'ABC'.repeat(10);
}
check(natives(), 'packed native targets');
function math(source) {
    let n = 0;
    for (let i = 0; i < 30; i++) n += Math.max.apply(null, source);
    return n;
}
check(math([1, 2]) === 60, 'native inherited apply');
let ownReads = 0;
Object.defineProperty(Math.max, 'apply', {
    configurable: true,
    get() { ++ownReads; return () => 6; },
});
check(math([1, 2]) === 180 && ownReads === 30, 'native own apply getter invalidates inherited lookup');
delete Math.max.apply;
check(math([1, 2]) === 60, 'deleting the shadow exposes Function.prototype.apply');
function mixedMax(source) {
    let n = 0;
    for (let i = 0; i < 30; i++) n += Math.max.apply(null, source);
    return n;
}
const mixed = ['1', 2, 3, 4];
check(mixedMax(mixed) === 120, 'wide primitive coercion');
let converted = 0;
mixed[0] = {valueOf() { ++converted; return 5; }};
check(mixedMax(mixed) === 150 && converted === 30, 'wide extrema leave the trace before object coercion');
function angles(source) {
    let sum = 0;
    for (let i = 0; i < 30; i++) sum += Reflect.apply(Math.atan2, null, source);
    return sum;
}
check(Math.abs(angles([1, -1]) - 22.5 * Math.PI) < 1e-12, 'packed typed signature');
check(Reflect.apply(String.fromCharCode, null, [0x10041, 98]) === 'Ab', 'variadic code units');
check(Object.is(Math.max.apply(null, [-0, 0]), 0) && Number.isNaN(Math.max.apply(null, [NaN, 1])), 'Math extrema retain JS numeric semantics');
const alias = [1, 2];
check(Array.prototype.push.apply(alias, alias) === 4 && alias.join(',') === '1,2,1,2', 'mutation snapshots its own source');

function throws(Type, body, message) {
    try { body(); } catch (e) { check(e instanceof Type, message + ': ' + e); return; }
    throw new Error(message + ': did not throw');
}
class C {}
reads = '';
throws(TypeError, () => C.apply(null, withGetters), 'class via apply');
throws(TypeError, () => Reflect.apply(C, null, withGetters), 'class via Reflect');
check(reads === 'l01l01', 'class rejects after array-like reads');
reads = '';
throws(TypeError, () => Function.prototype.apply.call({}, null, []), 'non-callable via apply');
throws(TypeError, () => Reflect.apply({}, null, withGetters), 'non-callable via Reflect');
check(reads === '', 'non-callable rejects before array-like reads');
throws(TypeError, () => add.apply(null, 'abc'), 'strings are not argument objects');
throws(TypeError, () => Reflect.apply(add, null, null), 'Reflect rejects a nullish list');
throws(TypeError, () => Reflect.apply(add, null), 'Reflect rejects an omitted list');
const huge = {length: 2 ** 32, get 0() { throw new Error('oversize read'); }};
throws(RangeError, () => add.apply(null, huge), 'Function.apply argument count limit');
throws(RangeError, () => Reflect.apply(add, null, huge), 'Reflect.apply argument count limit');

// STDOUT: function apply ok
console.log('function apply ok');
