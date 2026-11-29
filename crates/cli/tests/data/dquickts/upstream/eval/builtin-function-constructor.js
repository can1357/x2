// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_function, Function constructor case) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_function; the rest is ../builtin/function.js.
import { assert, assert_throws, throw_error } from "../builtin/assert.js";

function test_function_constructor()
{
    var r;

    r = new Function("a", "b", "return a + b;");
    assert(r(2,3), 5, "function");
}

test_function_constructor();
console.log("ok");
