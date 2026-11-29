// RUN: --jit=off --baseline=off %s
// STDOUT: callback_kernel_sites.out
// Both map PCs belong to the same caller. The first also sees two callback codes.
function project(source, callback, last) {
    if (!last) return source.map(callback)[0];
    return source.map(callback)[source.length - 1];
}

const failure = {};
function makeShift(delta, fail) {
    function shift(value, index, source) {
        if (fail) {
            source[index] = value + 1;
            if (index === 197) throw failure;
        }
        return value + delta;
    }
    return shift;
}
function scale(value) { return 2 * value; }

const source = [];
for (let i = 0; i < 1024; i++) source.push(i + 1);
for (let i = 0; i < 16; i++) {
    const shift = makeShift(i, false);
    if (project(source, shift, false) !== 1 + i ||
        project(source, scale, false) !== 2 ||
        project(source, shift, true) !== 1024 + i) throw Error('wrong callback or capture');
}
try {
    project(source, makeShift(0, true), false);
    throw Error('callback did not throw');
} catch (error) {
    if (error !== failure) throw error;
}
for (let i = 0; i < source.length; i++) {
    if (source[i] !== i + 1 + (i <= 197 ? 1 : 0)) throw Error('skipped or replayed index ' + i);
}
// The size of a forwarding callback does not describe the work of its callee.
let visits = 0;
function transform(value) { visits++; return value + 7; }
function forward(value) { return transform(value); }
function forwarded(rows) { return rows.map(forward); }
for (let pass = 0; pass < 3; ++pass) {
    const values = forwarded(source);
    if (values[0] !== 9 || values[1023] !== 1031) throw Error('forwarded map');
    if (pass === 0) console.error('initial forwarded traversal complete');
}
if (visits !== 3 * source.length) throw Error('forwarded callback replay');
// First compile dense paths, then delete a source element inside the callback.
let mutate = false, visited = 0;
function visit(value, i, all) {
    visited++;
    if (mutate && i === 5) delete all[6];
    return value + 1;
}
function projectSparse(items) { return items.map(visit); }
const dense = Array.from({length: 256}, (_, i) => i);
for (let pass = 0; pass < 16; ++pass) projectSparse(dense);
mutate = true;
visited = 0;
const sparse = projectSparse(dense);
if (visited !== 255 || sparse.length !== 256 || 6 in sparse || sparse[7] !== 8)
    throw Error('gap replayed callback or wrote a skipped index');
console.log('callback sites ok');
