// Sequential float sums of independent quotients and products whose integer parts the trace
// computes (spectral-norm's `t += u[j] / a(i, j)`), over Float64Array and arrays of doubles,
// with special values, odd and even lengths, negative and overflowing integer parts.
// Every result is printed as its bits.

function a(i, j) {
    return ((i + j) * (i + j + 1) >>> 1) + i + 1;
}

function quotients(u, i, n) {
    let t = 0;
    for (let j = 0; j < n; j++) {
        t += u[j] / a(i, j);
    }
    return t;
}

function transposed(u, i, n) {
    let t = 0;
    for (let j = 0; j < n; j++) {
        t += u[j] / a(j, i);
    }
    return t;
}

function roots(u, n) {
    let t = 0;
    for (let j = 0; j < n; j++) {
        t += u[j] / Math.sqrt(j + 1);
    }
    return t;
}

function products(u, i, n) {
    let t = 0;
    for (let j = 0; j < n; j++) {
        t += u[j] * ((i - j) * (j - i));
    }
    return t;
}

const view = new Float64Array(1);
const word = new BigUint64Array(view.buffer);
function bits(x) {
    view[0] = x;
    return word[0].toString(16);
}

const specials = [1, -0, 0, NaN, Infinity, -Infinity, 5e-324, 1e308, -2.5, 3, 0.1, -1e-310];
const lengths = [0, 1, 2, 3, 7, 64, 65];
const starts = [0, 3, -5, -1, 2 ** 22, 2 ** 23 + 5];
const out = [];
for (const n of lengths) {
    const values = [];
    for (let k = 0; k < n; k++) {
        values.push(k % 5 === 4 ? specials[(k / 5) % specials.length | 0] : 1 + k / 7);
    }
    for (const u of [Float64Array.from(values), values.slice()]) {
        for (const i of starts) {
            out.push(bits(quotients(u, i, n)), bits(transposed(u, i, n)), bits(products(u, i, n)));
        }
        out.push(bits(roots(u, n)));
    }
}
for (let round = 0; round < 40; round++) {
    const u = new Float64Array(200).fill(1);
    u[round] = specials[round % specials.length];
    out.push(bits(quotients(u, round, 200 - round % 2)));
}
console.log(out.join(' '));
console.log('reductions ok');
