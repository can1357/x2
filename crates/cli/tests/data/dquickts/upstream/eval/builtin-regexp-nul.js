// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_regexp, eval case) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_regexp; the rest is ../builtin/regexp.js.
import { assert, assert_throws, throw_error } from "../builtin/assert.js";

function test_regexp_eval()
{
    var a;

    a = eval("/\0a/");
    assert(a.toString(), "/\0a/");
    assert(a.exec("\0a")[0], "\0a");
}

test_regexp_eval();
console.log("ok");
