// RUN: --jit=off --baseline=off %s

function check(ok, message) { if (!ok) throw new Error(message); }

const backing = new Int32Array([88, -2147483648, 0, 1, -7, -7, 2147483647, -7, 99]);
const a = backing.subarray(1, -1);
check(a.indexOf(-7, 1) === 3 && a.indexOf(-7, 4) === 4 && a.indexOf(-7, -1) === 6, 'first match in shifted window');
check(a.includes(-7, 6) && !a.includes(-7, 7) && a.lastIndexOf(-7) === 6, 'window edges and reverse');
check(!a.includes(88) && a.indexOf(99) === -1 && a.indexOf(-0) === 1, 'view bounds and signed zero');
check(a.indexOf(-2147483648) === 0 && a.indexOf(2147483647) === 5, 'signed endpoints');
const boxed = {valueOf() { throw new Error('coerced needle'); }};
for (const needle of [-2147483649, 2147483648, 4294967296, 1.5, NaN, Infinity, '1', 1n, true, boxed]) {
    check(a.indexOf(needle) === -1 && !a.includes(needle), 'needle must be an exact signed Number');
}
check(a.indexOf(-7, {valueOf() { backing[2] = -7; return 1; }}) === 1, 'fromIndex writes through an alias');

const rab = new ArrayBuffer(16, {maxByteLength: 32});
const tracking = new Int32Array(rab);
check(tracking.indexOf(23, {valueOf() { rab.resize(32); tracking[4] = 23; return 0; }}) === -1, 'growth cannot extend the search');
check(tracking.includes(undefined, {valueOf() { rab.resize(16); return -2; }}), 'shrink creates undefined slots at the old relative index');
check(tracking.indexOf(0, {valueOf() { rab.resize(4); return -2; }}) === -1, 'shrink removes the searched suffix');
check(tracking.includes(undefined, {valueOf() { rab.transfer(); return 0; }}), 'detach during coercion creates undefined slots');

const shared = new Int32Array(new SharedArrayBuffer(32));
Atomics.store(shared, 6, -3);
check(shared.indexOf(-3, 2) === 6 && shared.includes(-3), 'shared views observe atomic stores');
// STDOUT: int32 search ok
console.log('int32 search ok');
