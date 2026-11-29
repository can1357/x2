// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_bigint_product_call.js.out

const p = (1n << 256n) - (1n << 37n) - 17n;
const config = { m: p };
function residue(v, m = config.m) {
    const r = v % m;
    return r >= 0n ? r : r + m;
}
function run(reduce, n, x, y, positive, negative) {
    for (let i = 0; i < n; i++) {
        const a = i % 2 ? x : -x;
        if (reduce(a * y) !== (i % 2 ? positive : negative)) throw new Error('bad product');
    }
}
run(residue, 900, p - 2n, p - 3n, 6n, p - 6n);
run(residue, 100, p, p - 3n, 0n, 0n);
const wide = p << 1200n;
run(residue, 40, wide + 2n, wide + 3n, 6n, p - 6n);
config.m = -p;
run(residue, 40, p - 2n, p - 3n, 6n, -p - 6n);
config.m = 0n;
let failed = false;
try { run(residue, 1, p, p, 0n, 0n); } catch (e) { failed = e instanceof RangeError; }
if (!failed) throw new Error('lost zero divisor');
let reads = 0;
Object.defineProperty(config, 'm', { get() { reads++; return p; } });
run(residue, 200, p - 2n, p - 3n, 6n, p - 6n);
if (reads !== 200) throw new Error('replayed getter');
let escaped;
function keep(v) { escaped = v; return residue(v); }
run(keep, 300, p - 2n, p - 3n, 6n, p - 6n);
if (escaped !== (p - 2n) * (p - 3n)) throw new Error('lost product');
console.log('product calls ok');
