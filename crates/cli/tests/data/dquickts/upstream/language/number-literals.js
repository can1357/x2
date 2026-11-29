// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_language.js (test_number_literals) at 6a051e88d97c; see ../LICENSE.
// Adapted: `01.a` (a legacy octal literal) needs a sloppy script goal and is not ported;
// Adapted: eval('0.a') is the compile-error case "0.a" in dquickts_conformance.rs.
import { assert, assert_throws } from "./assert.js";

function test_number_literals()
{
    assert(0.1.a, undefined);
    assert(0x1.a, undefined);
    assert(0b1.a, undefined);
    /* assert(01.a, undefined): needs a sloppy script goal */
    assert(0o1.a, undefined);
    /* assert_throws(SyntaxError, () => eval('0.a')): compile-error case */
}

test_number_literals();
console.log("ok");
