// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_language.js (test_function_expr_name, strict eval case) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_function_expr_name; see ../language/function-expr-name.js.
import { assert, assert_throws } from "../language/assert.js";

function test_function_expr_name_eval()
{
    var f;

    f = function myfunc() {
        "use strict";
        eval("myfunc = 1");
    };
    assert_throws(TypeError, f);
}

test_function_expr_name_eval();
console.log("ok");
