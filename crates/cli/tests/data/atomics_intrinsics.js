// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// ONLY: macos linux
// STDOUT: atomics intrinsics ok

const { Worker, isMainThread, workerData } = require('node:worker_threads');

function check(ok, message) { if (!ok) throw new Error(message); }
function throws(f, ErrorKind, message) {
    try { f(); }
    catch (e) {
        check(e instanceof ErrorKind && e.code === undefined && e.message === message, `${e.name}: ${e.message}`);
        return;
    }
    throw new Error(`expected ${ErrorKind.name}: ${message}`);
}

function operations(a, first, before, one, zero, minusOne, min, nextMin, max, allOnes) {
    for (let i = 0; i < 80; i++) {
        check(Atomics.store(a, 1, first) === first, 'store returns the unwrapped argument');
        check(Atomics.load(a, 1) === min, 'load sees wrapped store');
        check(Atomics.sub(a, 1, one) === min, 'sub returns old minimum');
        check(Atomics.add(a, 1, one) === max, 'add sees underflow and overflows');
        check(Atomics.or(a, 1, one) === min, 'or sees wrapped add');
        check(Atomics.xor(a, 1, one) === nextMin, 'xor sees or');
        check(Atomics.and(a, 1, one) === min, 'and sees xor');
        check(Atomics.exchange(a, 1, minusOne) === zero, 'exchange sees and');
        check(Atomics.compareExchange(a, 1, zero, one) === allOnes, 'failed compareExchange');
        check(Atomics.load(a, 1) === allOnes, 'failed compareExchange does not write');
        check(Atomics.compareExchange(a, 1, minusOne, first) === allOnes, 'successful wrapped compareExchange');
        check(Atomics.load(a, 1) === min && Atomics.load(a, 0) === before, 'compareExchange only writes the selected element');
    }
}

function loadLoop(a, index) {
    let total = 0;
    for (let i = 0; i < 100; i++) total += Atomics.load(a, index);
    return total;
}

function aliasedWrite(view, storeView, dataView) {
    for (let i = 0; i < 80; i++) {
        const before = view[0];
        Atomics.store(storeView, 1, i);
        check(before === i - 1 && view[0] === i && dataView.getInt8(1) === i, 'atomic store invalidates alias reads');
    }
}

function bump(cells) {
    for (let i = 0; i < 20000; i++) Atomics.add(cells, 0, 1);
}

async function main() {
    const kinds = [
        [Int8Array, -128, 127], [Uint8Array, 0, 255],
        [Int16Array, -32768, 32767], [Uint16Array, 0, 65535],
        [Int32Array, -2147483648, 2147483647], [Uint32Array, 0, 4294967295],
        [BigInt64Array, -(1n << 63n), (1n << 63n) - 1n], [BigUint64Array, 0n, (1n << 64n) - 1n],
    ];
    for (const [Kind, min, max] of kinds) {
        const big = typeof min === 'bigint';
        const zero = big ? 0n : 0;
        const one = big ? 1n : 1;
        const allOnes = min < zero ? -one : max;
        const above = big ? max + 1n + (3n << 64n) : max + 1;
        const width = Kind.BYTES_PER_ELEMENT;
        for (const Backing of [ArrayBuffer, SharedArrayBuffer]) {
            const backing = new Backing(width * 3);
            const a = new Kind(backing, width, 2);
            a[0] = one;
            operations(a, above, one, one, zero, -one, min, min + one, max, allOnes);
            if (big) {
                const negative = -(1n << 100n) + 5n;
                check(Atomics.store(a, 1, negative) === negative && Atomics.load(a, 1) === 5n, 'negative wide BigInt');
            }
        }
    }
    const ordinary = new Int32Array(2);
    const aliases = new Int8Array([-1, -1]);
    aliasedWrite(aliases.subarray(1), aliases, new DataView(aliases.buffer));
    for (const m of ['load', 'store', 'add', 'sub', 'and', 'or', 'xor', 'exchange', 'compareExchange']) {
        const fn = Atomics[m];
        const d = Object.getOwnPropertyDescriptor(Atomics, m);
        check(fn.name === m && fn.length === (m === 'load' ? 2 : m === 'compareExchange' ? 4 : 3), 'function metadata');
        check(d.value === fn && d.writable && d.configurable && !d.enumerable, 'namespace descriptor');
        throws(() => fn(ordinary, ordinary.length, 1, 0), RangeError, 'Access index out of bounds for atomic access.');
        throws(() => fn(ordinary, -1, 1, 0), RangeError, 'accessIndex cannot be negative');
    }
    check(Atomics.load(new class extends Int16Array {}(1), 0) === 0, 'integer view subclass');
    throws(() => Atomics.load({}, 0), TypeError, 'Argument needs to be a typed array.');
    throws(() => Atomics.load(new Uint8ClampedArray(1), 0), TypeError,
        'Typed array argument must be an Int8Array, Int16Array, Int32Array, Uint8Array, Uint16Array, Uint32Array, BigInt64Array, or BigUint64Array.');
    throws(() => Atomics.load(ordinary, 0n), TypeError, "Conversion from 'BigInt' to 'number' is not allowed.");
    throws(() => Atomics.load(ordinary, Infinity), RangeError, 'accessIndex larger than (2 ** 53) - 1');
    throws(() => Atomics.add(new BigInt64Array(1), 0, 1), TypeError, 'Invalid argument type in ToBigInt operation');
    check(Object.is(Atomics.store(ordinary, -0, -0), 0), 'store normalizes minus zero');
    check(Object.is(Atomics.store(ordinary, NaN, NaN), 0), 'store handles NaN and NaN index');
    check(Atomics.store(new BigUint64Array(1), 0, '18446744073709551617') === 18446744073709551617n, 'store returns the full coerced BigInt');

    const rab = new ArrayBuffer(16, {maxByteLength: 32});
    const fixed = new Int32Array(rab, 4, 2);
    const tracking = new Int32Array(rab, 4);
    Atomics.store(tracking, 1, 7);
    for (let i = 0; i < 20; i++) check(loadLoop(fixed, 1) === 700, 'warm fixed view');
    throws(() => loadLoop(fixed, 2), RangeError, 'Access index out of bounds for atomic access.');
    const invalid = 'Underlying ArrayBuffer has been detached from the view or out-of-bounds';
    rab.resize(8);
    throws(() => loadLoop(fixed, 1), TypeError, invalid);
    for (let i = 0; i < 20; i++) check(loadLoop(tracking, 0) === 0, 'warm tracking view');
    rab.resize(16);
    const order = [];
    throws(() => Atomics.compareExchange(tracking,
        {valueOf() { order.push('index'); rab.resize(8); return 1; }},
        {valueOf() { order.push('expected'); return 0; }},
        {valueOf() { order.push('replacement'); return 9; }}), TypeError, invalid);
    check(order.join(',') === 'index,expected,replacement', 'compareExchange captures length before coercion');
    rab.transfer();
    throws(() => loadLoop(tracking, 0), TypeError, invalid);
    throws(() => Atomics.store(fixed, 0, 1), TypeError, invalid);

    const gsab = new SharedArrayBuffer(8, {maxByteLength: 24});
    const growing = new Int32Array(gsab, 4);
    for (let i = 0; i < 20; i++) check(loadLoop(growing, 0) === 0, 'warm growable shared view');
    gsab.grow(24);
    Atomics.store(growing, 3, 5);
    check(loadLoop(growing, 3) === 500, 'tracking view follows shared growth');

    const descriptor = Object.getOwnPropertyDescriptor(Atomics, 'load');
    let gets = 0;
    Object.defineProperty(Atomics, 'load', {
        configurable: true,
        get() { gets++; return descriptor.value; },
    });
    check(loadLoop(growing, 3) === 500 && gets === 100, 'changing the method to an accessor is observable');
    Object.defineProperty(Atomics, 'load', descriptor);
    const originalAtomics = Atomics;
    globalThis.Atomics = { load() { return 11; } };
    check(loadLoop(growing, 3) === 1100, 'rebinding the Atomics global is observable');
    globalThis.Atomics = originalAtomics;

    const sab = new SharedArrayBuffer(8);
    const cells = new Int32Array(sab);
    const worker = new Worker(__filename, {workerData: sab});
    const exit = new Promise((resolve) => worker.once('exit', resolve));
    await new Promise((resolve) => worker.once('online', resolve));
    Atomics.store(cells, 1, 1);
    Atomics.notify(cells, 1);
    bump(cells);
    check(await exit === 0 && Atomics.load(cells, 0) === 40000, 'contended shared increment');
    console.log('atomics intrinsics ok');
}

if (isMainThread) {
    main().catch((e) => { throw e; });
} else {
    const cells = new Int32Array(workerData);
    Atomics.wait(cells, 1, 0);
    bump(cells);
}
