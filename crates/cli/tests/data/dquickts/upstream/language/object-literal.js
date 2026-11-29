// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_language.js (test_object_literal) at 6a051e88d97c; see ../LICENSE.
// Adapted: module code is strict: `var a;` declares the variable upstream assigns as a sloppy implicit global.
import { assert, assert_throws } from "./assert.js";

function test_object_literal()
{
    var x = 0, get = 1, set = 2, async = 3;
    var a; /* adapted: see the header */
    a = { get: 2, set: 3, async: 4, get a(){ return this.get} };
    assert(JSON.stringify(a), '{"get":2,"set":3,"async":4,"a":2}');
    assert(a.a === 2);

    a = { x, get, set, async };
    assert(JSON.stringify(a), '{"x":0,"get":1,"set":2,"async":3}');
}

test_object_literal();
console.log("ok");
