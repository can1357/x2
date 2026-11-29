// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_language.js (test_labels, test_labels2) at 6a051e88d97c; see ../LICENSE.
// Adapted: the `with ({}) x: { break x; };` statement needs a sloppy script goal and is not ported.
import { assert, assert_throws } from "./assert.js";

function test_labels()
{
    do x: { break x; } while(0);
    if (1)
        x: { break x; }
    else
        x: { break x; }
    /* with ({}) x: { break x; }; -- needs a sloppy script goal */
    while (0) x: { break x; };
}

function test_labels2()
{
    while (1) label: break
    var i = 0
    while (i < 3) label: {
        if (i > 0)
            break
        i++
    }
    assert(i, 1)
    for (;;) label: break
    for (i = 0; i < 3; i++) label: {
        if (i > 0)
            break
    }
    assert(i, 1)
}

test_labels();
test_labels2();
console.log("ok");
