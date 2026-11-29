// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_language.js (test_function_expr_name, strict cases) at 6a051e88d97c; see ../LICENSE.
// Adapted: only the strict mode cases run: the non-strict ones need a sloppy script goal (not ported),
// Adapted: the strict eval case is ../eval/language-function-expr-name.js.
import { assert, assert_throws } from "./assert.js";

function test_function_expr_name()
{
    var f;

    /* strict mode test : assignment to the function name raises a
       TypeError exception */

    f = function myfunc() {
        "use strict";
        myfunc = 1;
    };
    assert_throws(TypeError, f);

    f = function myfunc() {
        "use strict";
        (() => {
            myfunc = 1;
        })();
    };
    assert_throws(TypeError, f);

    /* the eval("myfunc = 1") case: see ../eval/language-function-expr-name.js */
}

test_function_expr_name();
console.log("ok");
