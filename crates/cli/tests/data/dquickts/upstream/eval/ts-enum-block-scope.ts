// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_typescript.ts (test_enums, block scope assertion) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_enums with the block it checks; the rest is ../ts/enums.ts.
import { assert } from "../assert.js";

function test_enums_block_scope() {
    /* block scoped */
    {
        enum Inner { A = 5 }
        assert(Inner.A, 5);
    }
    assert(eval("typeof Inner"), "undefined", "block scoped enum");
}

test_enums_block_scope();
console.log("ok");
