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
console.log('callback sites ok');
