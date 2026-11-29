// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// IGNORE: non-strict Function code: a failed element assignment is silent
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_immutable_array_buffer, Function case) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_immutable_array_buffer with the setup of `buf` and `a` it needs;
// Adapted: the rest is ../builtin/immutable-array-buffer.js.
import { assert, assert_throws, throw_error } from "../builtin/assert.js";

function test_immutable_array_buffer_function()
{
    var src, buf, a;
    /* the buffer of test_immutable_array_buffer at this point */
    src = new ArrayBuffer(4, { maxByteLength: 8 });
    new Uint8Array(src).set([1, 2, 3, 4]);
    buf = src.transferToImmutable(6);
    a = new Uint8Array(buf);
    assert(Function("a", "a[0] = 9; a[-1] = 9; return a[0]")(a), 1);
}

test_immutable_array_buffer_function();
console.log("ok");
