// RUN: %tiers %s
// STDOUT: typed word sites ok

function assert(ok, message) { if (!ok) throw new Error(message); }
function exchange(a, key, value) { const old = a[key]; a[key] = value; return old; }

for (const [T, lo, hi] of [[Int8Array, -1, 1], [Uint8Array, 255, 1],
        [Int16Array, -1, -255], [Uint16Array, 65535, 65281],
        [Int32Array, -1, -255], [Uint32Array, 4294967295, 4294967041]]) {
    const whole = new T(6), view = whole.subarray(2, 4);
    whole.fill(13);
    for (let k = 0; k < 128; ++k) {
        const previous = exchange(view, k & 1, -1);
        assert(previous === (k < 2 ? 13 : lo), 'warm width/offset');
    }
    assert(exchange(view, -0, 2 ** 32 - 255) === lo && whole[2] === hi, 'wrapped store');
    assert(whole[1] === 13 && whole[4] === 13, 'neighbor overwritten');
    let calls = 0;
    const coercive = {valueOf() { calls++; return 3; }};
    assert(exchange(view, 12, coercive) === undefined && calls === 1, 'out-of-range coercion');
    assert(exchange(view, 0.5, coercive) === undefined && calls === 2, 'fractional coercion');
    assert(exchange(view, '01', 41) === undefined && view['01'] === 41, 'ordinary named property');
}
const ordinary = {0: 99}, proxy = new Proxy(ordinary, {get(t, k) { return t[k] + 2; }});
assert(exchange(proxy, 0, 22) === 101 && ordinary[0] === 22, 'wrong receiver');
const data = new DataView(new ArrayBuffer(8)); data[0] = 14;
assert(exchange(data, 0, 17) === 14 && data.getInt8(0) === 0, 'other native brand');
const rab = new ArrayBuffer(16, {maxByteLength: 32}), fixed = new Int32Array(rab, 8, 2);
function meta(a) { return `${a.length}/${a.byteLength}/${a.byteOffset}`; }
for (let k = 0; k < 128; k++) {
    exchange(fixed, 0, k);
    assert(meta(fixed) === '2/8/8', 'live metadata');
}
rab.resize(8); assert(exchange(fixed, 0, 99) === undefined, 'shrunk fixed view');
assert(meta(fixed) === '0/0/0', 'out-of-bounds metadata');
rab.resize(16); assert(exchange(fixed, 0, 44) === 0 && fixed[0] === 44, 'regrown view');
assert(meta(fixed) === '2/8/8', 'regrown metadata');
const moved = rab.transfer(); assert(exchange(fixed, 0, 55) === undefined && new Int32Array(moved)[2] === 44, 'detached');
assert(meta(fixed) === '0/0/0', 'detached metadata');

function lengthOf(view) { return view.length; }
const plain = new Int16Array(5), kind = Int16Array.prototype, parent = Object.getPrototypeOf(kind);
function trainLength() {
    for (let k = 0; k < 64; k++) assert(lengthOf(plain) === 5, 'native length');
}
trainLength();
Object.defineProperty(kind, 'length', {configurable: true, get() { return this === plain ? 17 : 0; }});
assert(lengthOf(plain) === 17, 'kind shadows shared accessor');
delete kind.length;
trainLength();
Object.setPrototypeOf(kind, {length: 18});
assert(lengthOf(plain) === 18, 'kind prototype reparented');
Object.setPrototypeOf(kind, parent);
trainLength();
const descriptor = Object.getOwnPropertyDescriptor(parent, 'length');
Object.defineProperty(parent, 'length', {configurable: true, get() { return this === plain ? 21 : 0; }});
assert(lengthOf(plain) === 21, 'shared length getter replaced');
Object.defineProperty(parent, 'length', descriptor);
trainLength();
const own = new Int16Array(5);
Object.defineProperty(own, 'length', {value: 19});
assert(lengthOf(own) === 19, 'instance shadows length');
const reparented = new Int16Array(5);
Object.setPrototypeOf(reparented, {length: 20});
assert(lengthOf(reparented) === 20, 'instance reparented');
const big = new BigInt64Array(1); let rejected = false;
try { exchange(big, 0, 2); } catch (err) { rejected = err instanceof TypeError; }
assert(rejected && big[0] === 0n, 'BigInt conversion');
console.log('typed word sites ok');
