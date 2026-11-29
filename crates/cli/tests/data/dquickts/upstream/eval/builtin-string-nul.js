// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_string, eval case) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_string; the rest is ../builtin/string.js.
import { assert, assert_throws, throw_error } from "../builtin/assert.js";

function test_string_eval()
{
    assert(eval('"\0"'), "\0");
}

test_string_eval();
console.log("ok");
