// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT: separate -256.5 -256.5
// STDOUT: aliased 111.25
// STDOUT: shared buffer -256.5 -256.5
// STDOUT: short 67
// STDOUT: grid -2 21 -2 49 true 18
// STDOUT: typed loop proofs ok

// A DP row whose inner loop scales its counter (`3 * j`), stops on `j === m` inside an
// inclusive `j <= m` loop, reads loop-invariant elements of one view and writes another.
// The JIT hoists the index and overflow checks and forwards the invariant reads only while
// the views' bytes are apart; views of one buffer that overlap must see every write.
function row(out, av, bv, p, m) {
    for (let j = 1; j <= m; j++) {
        const up = out[j];
        if (j === m) { out[j] = up + av[p]; continue; }
        out[j] = up + av[p] * bv[3 * j] + av[p + 1] * bv[3 * j + 1] - av[p + 2] * bv[3 * j + 2];
    }
}

function total(view) {
    let sum = 0;
    for (let i = 0; i < view.length; i++) sum += view[i];
    return sum;
}

const m = 12;
const bv = new Float32Array(3 * m);
for (let i = 0; i < bv.length; i++) bv[i] = (i % 7) - 2.5;

// Separate buffers: the reads stay invariant.
const av = new Float64Array([1.5, -2, 0.25, 3, 4, 5]);
const results = [];
for (let pass = 0; pass < 2; pass++) {
    const out = new Float64Array(m + 1);
    for (let k = 0; k < 40; k++) row(out, av, bv, k % 3, m);
    results.push(total(out));
}
console.log('separate', results.join(' '));

// `av` views `out`'s buffer: av[0..2] are out[2..4], which the loop writes as it goes.
{
    const buffer = new ArrayBuffer(8 * (m + 1));
    const out = new Float64Array(buffer);
    const alias = new Float64Array(buffer, 16, 4);
    let sum = 0;
    for (let k = 0; k < 40; k++) {
        out.fill(0.5);
        row(out, alias, bv, 0, m);
        sum += total(out);
    }
    console.log('aliased', sum);
}

// Disjoint views of one buffer are told apart at run time.
{
    const buffer = new ArrayBuffer(8 * (m + 1) + 8 * 6);
    const sums = [];
    for (let pass = 0; pass < 2; pass++) {
        const out = new Float64Array(buffer, 0, m + 1);
        out.fill(0);
        const coords = new Float64Array(buffer, 8 * (m + 1), 6);
        coords.set(av);
        for (let k = 0; k < 40; k++) row(out, coords, bv, k % 3, m);
        sums.push(total(out));
    }
    console.log('shared buffer', sums.join(' '));
}

// One element short: bv[3 * (m - 1) + 2] reads undefined in the last full column.
{
    const short = new Float32Array(3 * m - 1).fill(1);
    const out = new Float64Array(m + 1);
    for (let k = 0; k < 40; k++) {
        out.fill(0);
        row(out, av, short, 0, m);
    }
    let finite = 0;
    for (let j = 1; j <= m; j++) if (Number.isFinite(out[j])) finite += j;
    console.log('short', finite);
}

// The column index as a choice (`j === m ? 0 : 3 * j`) and a flag at `i * width + j`, an
// offset fixed for the inner loop: both proved through the choice's arms and the offset.
function grid(out, flags, bv, n, m) {
    const width = m + 1;
    for (let i = 1; i <= n; i++) {
        for (let j = 1; j <= m; j++) {
            const q = j === m ? 0 : 3 * j;
            const cost = out[j] + bv[q] - bv[q + 1] * bv[q + 2];
            if (cost <= out[j - 1]) flags[i * width + j] = 1;
            out[j] = cost * 0.5;
        }
    }
}
{
    const sums = [];
    for (const n of [3, 7]) {
        const out = new Float64Array(m + 1), flags = new Uint8Array((n + 1) * (m + 1));
        for (let k = 0; k < 30; k++) grid(out, flags, bv, n, m);
        sums.push(total(out), total(flags));
    }
    // One element short: the last column's choice reads bv[2], every other bv[3 * j + 2].
    const out = new Float64Array(m + 1), flags = new Uint8Array(4 * (m + 1));
    for (let k = 0; k < 30; k++) grid(out, flags, bv.subarray(0, 3 * m - 1), 3, m);
    sums.push(Number.isNaN(total(out)), total(flags));
    console.log('grid', sums.join(' '));
}

console.log('typed loop proofs ok');
