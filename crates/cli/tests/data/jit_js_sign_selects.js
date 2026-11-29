// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// STDOUT: le 10000,100,10100,10100,0,10000,100,10000,100,10000
// STDOUT: lt 10000,100,0,0,0,10000,100,10000,100,10000
// STDOUT: swapped 100,10000,10100,10100,0,100,10000,100,10000,100
// STDOUT: mixed 10000,100,100,100,0,10000,100,10000,100,10000

// A boolean ternary of two sign tests of one number (`c ? r <= 0 : r >= 0`) tests the sign
// of the selected `-r` or `r` once. NaN fails every arm; both zeros pass `<=`/`>=` and
// fail `<`/`>` whichever arm is taken. Mixed predicates keep both compares.

"use strict";

function le(c, r) { return c ? r <= 0 : r >= 0; }
function lt(c, r) { return c ? r < 0 : r > 0; }
function swapped(c, r) { return c ? 0 <= r : 0 >= r; }
function mixed(c, r) { return c ? r <= 0 : r > 0; }

const values = [0.5, -0.5, 0, -0, NaN, 3, -3, Infinity, -Infinity, 1e-300];

// Per value: 1 for each pass with `c`, 100 for each without (100 of each). One loop per
// predicate, so each compiles its own trace.
function runLe() {
    const hits = new Array(values.length).fill(0);
    for (let i = 0; i < 2000; i++) {
        const k = i % values.length, c = ((i / values.length) | 0) % 2 === 0;
        if (le(c, values[k])) hits[k] += c ? 1 : 100;
    }
    return hits.join(',');
}

function runLt() {
    const hits = new Array(values.length).fill(0);
    for (let i = 0; i < 2000; i++) {
        const k = i % values.length, c = ((i / values.length) | 0) % 2 === 0;
        if (lt(c, values[k])) hits[k] += c ? 1 : 100;
    }
    return hits.join(',');
}

function runSwapped() {
    const hits = new Array(values.length).fill(0);
    for (let i = 0; i < 2000; i++) {
        const k = i % values.length, c = ((i / values.length) | 0) % 2 === 0;
        if (swapped(c, values[k])) hits[k] += c ? 1 : 100;
    }
    return hits.join(',');
}

function runMixed() {
    const hits = new Array(values.length).fill(0);
    for (let i = 0; i < 2000; i++) {
        const k = i % values.length, c = ((i / values.length) | 0) % 2 === 0;
        if (mixed(c, values[k])) hits[k] += c ? 1 : 100;
    }
    return hits.join(',');
}

console.log('le ' + runLe());
console.log('lt ' + runLt());
console.log('swapped ' + runSwapped());
console.log('mixed ' + runMixed());
