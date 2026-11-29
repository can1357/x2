// RUN: --jit=off --baseline=off --js-keep-dead-locals %s
// RUN: --baseline=always --js-keep-dead-locals %s
// RUN: --jit=on --jit-hotloop=2 --js-keep-dead-locals %s
// STDOUT: main.out

import {has} from "py:scope_probe";
function fail() { throw 7; }
function scopes() {
    const keep = {v: 1};
    if (keep.v !== 1) throw "bad initial value";
    let captured;
    for (let i = 0; i < 8; i++) {
        if (has("row")) throw "stale iteration";
        const row = {i};
        if (!has("row")) throw "missing in-scope binding";
        if (i === 3) { const value = row; captured = () => value.i; }
        if (i < 2) continue;
        if (i === 5) break;
    }
    if (has("i") || has("row") || captured() !== 3) throw "loop exit";
    try {
        { const temporary = {}; if (has("temporary")) fail(); }
    } catch (error) {
        if (has("temporary") || !has("error") || error !== 7) throw "catch entry";
    }
    if (has("error") || !has("keep")) throw "catch exit";
    let sum = 0;
    for (let j = 0; j < 3; j++) {
        try { const gone = {}; continue; }
        finally { if (has("gone") || !has("j")) throw "finally scope"; sum += j; }
    }
    return sum;
}
console.log(scopes());
