// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=off --baseline=always %s
// STDOUT: jit_array_search_front.js.out

function check(ok, message) { if (!ok) throw new Error(message); }

// A short integer table is invariant until an element is overwritten, even when
// the write is through an alias. Duplicates choose distinct first/last positions.
function shortSearch(a, other) {
    for (let i = 0; i < 256; i++) {
        const target = (i & 31) - 16;
        if (i === 128) other[1] = 7;
        const first = target === 4 ? 0 : target === -1 ? (i < 128 ? 1 : 5)
            : target === 0 ? 2 : target === 7 ? (i < 128 ? 4 : 1) : -1;
        const last = target === 4 ? 3 : target === -1 ? 5 : target === 0 ? 2 : target === 7 ? 4 : -1;
        check(a.includes(target) === (first !== -1), 'includes table');
        check(a.indexOf(target) === first && a.lastIndexOf(target) === last, 'index tables');
    }
}
const small = [4, -1, 0, 4, 7, -1];
shortSearch(small, small);

const numbers = [NaN, -0, 1.5, 1, 3, true, '1', 0, NaN, -0, 1];
function numericSearch(a) {
    for (let i = 0; i < 100; i++) {
        check(a.includes(NaN) && a.indexOf(NaN) === -1 && a.lastIndexOf(-NaN) === -1, 'NaN');
        check(a.indexOf(0) === 1 && a.lastIndexOf(-0) === 9, 'signed zero');
        check(a.indexOf(1, 3.9) === 3 && a.indexOf(true) === 5 && a.indexOf('1') === 6, 'strict');
        check(a.lastIndexOf(1) === 10 && a.lastIndexOf(1, undefined) === -1, 'omitted from');
        check(a.lastIndexOf(0, -4) === 7 && a.indexOf(-0, -2) === 9, 'negative from');
        check(!a.includes(1, Infinity) && a.lastIndexOf(1, -Infinity) === -1, 'infinity');
    }
}
numericSearch(numbers);

const sparse = [, 1, , 3];
check(sparse.includes(undefined) && sparse.indexOf(undefined) === -1 && sparse.lastIndexOf(undefined) === -1, 'holes');
const proto = Object.create(Array.prototype);
Object.defineProperty(proto, '0', {get() { this[1] = 42; return 0; }});
Object.setPrototypeOf(sparse, proto);
check(sparse.indexOf(42) === 1, 'inherited getter mutates subsequent element');
sparse[1] = 1;
check(sparse.includes(42), 'Get through inherited hole');
const coercion = [1, 2, 3];
let calls = 0;
check(coercion.includes(undefined, {valueOf() { calls++; coercion.length = 0; return 1; }}), 'capture original length');
check(calls === 1, 'fromIndex must not be replayed');
const reverse = [1, 2, 3];
check(reverse.lastIndexOf(9, {valueOf() { reverse[2] = 9; return Infinity; }}) === 2, 'reverse coercion');

const hole = [,];
let inherited = '';
Object.setPrototypeOf(hole, new Proxy(Array.prototype, {
    has(t, k) { inherited += 'h' + k; return false; },
    get(t, k) { inherited += 'g' + k; return 8; }
}));
check(Array.prototype.indexOf.call(hole, 8) === -1 && inherited === 'h0', 'prototype has trap');
inherited = '';
check(Array.prototype.includes.call(hole, 8) && inherited === 'g0', 'prototype get trap');

let seen = '';
const proxy = new Proxy([, 2], {
    has(t, k) { seen += 'h' + k; return k in t; },
    get(t, k) { seen += 'g' + k; return t[k]; }
});
check(Array.prototype.indexOf.call(proxy, 2) === 1 && seen === 'glengthh0h1g1', 'proxy Has/Get');
seen = '';
check(Array.prototype.includes.call(proxy, undefined) && seen === 'glengthg0', 'proxy Get');

function rotate(a) {
    for (let i = 0; i < 256; i++) {
        const front = a.shift();
        check(front.n === (i & 7), 'shift order');
        a.push(front);
    }
    for (let i = 0; i < 128; i++) {
        const last = a.pop();
        check(a.unshift(last) === 8 && a[0] === last, 'unshift order');
    }
}
rotate([{n:0}, {n:1}, {n:2}, {n:3}, {n:4}, {n:5}, {n:6}, {n:7}]);
const empty = [];
check(empty.shift() === undefined && empty.unshift() === 0 && empty.unshift(1,2,3,4) === 4, 'empty / bulk');
const gaps = [1, , 3];
check(gaps.shift() === 1 && !(0 in gaps) && gaps[1] === 3, 'sparse shift');
check(gaps.unshift(1) === 3 && !(1 in gaps), 'sparse unshift');
const over = [3, 4];
let intercepted = 0;
const parent = Object.create(Array.prototype);
Object.defineProperty(parent, '2', {set(v) { intercepted = v; }});
Object.setPrototypeOf(over, parent);
check(over.unshift(1) === 3 && intercepted === 4 && !Object.hasOwn(over, '2'), 'inherited tail setter');
check(over[0] === 1 && over[1] === 3, 'partial writes after setter');
console.log('array intrinsics ok');
