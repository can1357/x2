// RUN: --jit=off --baseline=off --gc-verify %s
// STDOUT: ../ok.out

import { set_threshold as $__x2_gc } from "py:gc";
$__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

const first = JSON.parse('[{"x":1,"y":0},{"x":2,"y":-0}]');
const next = JSON.parse('[{"x":3,"y":4},{"y":1,"x":2,"y":5}]');
first[1].x = 7;
check(first[0].x === 1 && next[0].x === 3 && 1 / first[1].y === -Infinity, "fresh values and negative zero");
check(JSON.stringify(next) === '[{"x":3,"y":4},{"y":5,"x":2}]', "duplicate and reordered keys");
check(JSON.stringify([1e-7, 1e-6, 1e20, 1e21, Infinity]) === '[1e-7,0.000001,100000000000000000000,1e+21,null]', "float notation");
check(JSON.stringify(JSON.parse('"\\ud800"')) === '"\\ud800"', "lone surrogate");
check(JSON.stringify([1], null, 2) === '[\n  1\n]', "numeric space");
check(JSON.stringify([1], null, '123456789😀') === '[\n123456789\ud83d1\n]', "space is ten UTF-16 units");
// Known Node v26.2.0 differential: V8 truncates gap at NUL, whereas ECMA-262 keeps it.
check(JSON.stringify([1], null, 'x\x00y') === '[\nx\x00y1\n]', "NUL in gap");
console.log("ok");
