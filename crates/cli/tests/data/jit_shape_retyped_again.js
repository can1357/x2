// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// A loop whose accumulator changes type again and again is retrained once; later changes
// get side traces. A loop whose item differs in type from pass to pass is never retrained.

// Int and float phases alternate.
function phases(n) {
    let s = 0, total = 0;
    for (let i = 0; i < n; i++) {
        s += i & 7;
        if ((i & 16383) === 16383) {
            total += s;
            s = (i & 16384) ? 0 : 0.5;
        }
    }
    return total + s;
}

// The sum is a float from the start; the items are ints and floats in turn.
function mixed(a, n) {
    let s = 0.25;
    for (let i = 0; i < n; i++) s += a[i & 3];
    return s;
}

// A number sum that becomes a string (non-ASCII, with a lone surrogate) and keeps growing,
// then a float, then an int again.
function text(n) {
    let s = 0, lengths = 0;
    for (let i = 0; i < n; i++) {
        if (i === 6000) s = "\u00e9\ud83d" + s;
        if (i === 12000) { lengths += s.length; s = 0.5; }
        if (i === 18000) { lengths += s; s = 7; }
        s += i & 1;
    }
    return [lengths, s];
}

// STDOUT: 1400006 350000.25 [9006.5,3007]
console.log(phases(400000), mixed([1, 2.5, 3, 0.5], 200000), JSON.stringify(text(24000)));
