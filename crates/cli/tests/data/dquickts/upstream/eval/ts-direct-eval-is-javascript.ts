// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_typescript.ts (test_rejected, direct eval and Function) at 6a051e88d97c; see ../LICENSE.
// Adapted: upstream runs evalTS("eval('let x: number = 1')"); this TypeScript module makes the same direct eval call.
import { assert, assertThrows } from "../assert.js";

function test_rejected_eval() {
    /* direct eval() and Function() are JavaScript */
    assertThrows(SyntaxError, () => eval('let x: number = 1'));
    assertThrows(SyntaxError, () => Function("let x: number = 1"));
}

test_rejected_eval();
console.log("ok");
