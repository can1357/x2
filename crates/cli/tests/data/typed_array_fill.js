// RUN: %tiers %s

function check(ok, message) { if (!ok) throw new Error(message); }

function checkFill(Type, value) {
    const a = new Type(11);
    const view = a.subarray(1, -1);
    const sentinel = Type === BigUint64Array ? 7n : 7;
    for (let i = 0; i < a.length; i++) a[i] = sentinel;
    view.fill(value, 1, -2);
    for (let i = 0; i < a.length; i++) {
        check(Object.is(a[i], i >= 2 && i < 8 ? value : sentinel), `${Type.name} element ${i}`);
    }
}

checkFill(Uint16Array, 0xabab);
checkFill(Uint16Array, 0x1234);
checkFill(Int32Array, -1);
checkFill(Int32Array, 0x12345678);
checkFill(Float32Array, -0);
checkFill(BigUint64Array, 0xababababababababn);
checkFill(BigUint64Array, 0x0123456789abcdefn);

const rab = new ArrayBuffer(24, {maxByteLength: 32});
const tracking = new Int32Array(rab, 4);
tracking.fill(23, -4, {valueOf() { rab.resize(16); return 5; }});
rab.resize(24);
check(tracking.join() === '0,23,23,0,0', 'shrink clips the old range to the new live length');

const shared = new Int32Array(new SharedArrayBuffer(20));
shared.subarray(1).fill(0x12345678, 0, -1);
check(Atomics.load(shared, 0) === 0 && Atomics.load(shared, 1) === 0x12345678 &&
      Atomics.load(shared, 3) === 0x12345678 && Atomics.load(shared, 4) === 0, 'shared fill bounds');
