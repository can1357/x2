// RUN: --jit=off --baseline=off %s
import { collect } from "py:gc";
import { getsizeof } from "py:sys";

const rows = Array.from({length: 2048}, (_, n) => ({n}));
let stride = 1;
function retain(row) { return row.n % stride === 0; }
function filter(source) { return source.filter(retain); }
let previous;
for (const step of [1, 1, 17, 0, 32, 1]) {
    stride = step;
    const result = filter(rows);
    const count = stride ? Math.ceil(rows.length / stride) : 0;
    if (result === previous || result.length !== count) throw Error("density or result identity");
    for (let i = 0; i < count; ++i) {
        if (result[i] !== rows[i * stride]) throw Error("accepted value/order");
    }
    previous = result;
}

// A large captured length alone must never reserve a correspondingly large backing.
const sparse = new Array(65536);
sparse[131] = {n: 1};
sparse[65535] = {n: 2};
stride = 0;
const empty = filter(sparse);
stride = 2;
const one = filter(sparse);
const smallBacking = getsizeof(new Array(32));
if (empty.length || one.length !== 1 || one[0] !== sparse[65535] ||
    getsizeof(empty) > smallBacking || getsizeof(one) > smallBacking) {
    throw Error("sparse output or backing");
}

const marker = {};
function editSource(source) {
    delete source[127];        // only the pending writer holds the pre-call value
    delete source[128];
    source.push({n: -2});      // beyond the captured length
    collect();
    source[129] = {n: -1};     // young value appended to the promoted output
}
function mutate(throwAt) {
    const source = Array.from({length: 512}, (_, n) => ({n}));
    let visits = 0;
    try {
        const result = source.filter((value, i, a) => {
            ++visits;
            if (i === 127) editSource(a);
            if (i === 131) { delete a[129]; collect(0); }
            if (i === throwAt) throw marker;
            return (i & 1) === 1;
        });
        if (throwAt >= 0 || visits !== 511 || result.length !== 256 ||
            result[63].n !== 127 || result[64].n !== -1) throw Error("mutation/throw");
    } catch (e) {
        if (e !== marker || throwAt < 0 || visits !== throwAt) throw e;
    }
}
mutate(-1);
mutate(-1);
mutate(385);
mutate(-1);
