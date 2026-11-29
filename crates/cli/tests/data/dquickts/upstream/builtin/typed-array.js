// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_typed_array) at 6a051e88d97c; see ../LICENSE.
// The test functions are unchanged.
import { assert, assert_throws, throw_error } from "./assert.js";

function test_typed_array()
{
    var buffer, a, i, str;

    a = new Uint8Array(4);
    assert(a.length, 4);
    for(i = 0; i < a.length; i++)
        a[i] = i;
    assert(a.join(","), "0,1,2,3");
    a[0] = -1;
    assert(a[0], 255);

    a = new Int8Array(3);
    a[0] = 255;
    assert(a[0], -1);

    a = new Int32Array(3);
    a[0] = Math.pow(2, 32) - 1;
    assert(a[0], -1);
    assert(a.BYTES_PER_ELEMENT, 4);

    a = new Uint8ClampedArray(4);
    a[0] = -100;
    a[1] = 1.5;
    a[2] = 0.5;
    a[3] = 1233.5;
    assert(a.toString(), "0,2,0,255");

    buffer = new ArrayBuffer(16);
    assert(buffer.byteLength, 16);
    a = new Uint32Array(buffer, 12, 1);
    assert(a.length, 1);
    a[0] = -1;

    a = new Uint16Array(buffer, 2);
    a[0] = -1;

    a = new Float16Array(buffer, 8, 1);
    a[0] = 1;

    a = new Float32Array(buffer, 8, 1);
    a[0] = 1;

    a = new Uint8Array(buffer);

    str = a.toString();
    /* test little and big endian cases */
    if (str !== "0,0,255,255,0,0,0,0,0,0,128,63,255,255,255,255" &&
        str !== "0,0,255,255,0,0,0,0,63,128,0,0,255,255,255,255") {
        assert(false);
    }

    assert(a.buffer, buffer);

    a = new Uint8Array([1, 2, 3, 4]);
    assert(a.toString(), "1,2,3,4");
    a.set([10, 11], 2);
    assert(a.toString(), "1,2,10,11");

    // https://github.com/quickjs-ng/quickjs/issues/1208
    buffer = new ArrayBuffer(16);
    a = new Uint8Array(buffer);
    a.fill(42);
    assert(a[0], 42);
    buffer.transfer();
    assert(a[0], undefined);

    var desc;
    buffer = new ArrayBuffer(2);
    a = new Uint16Array(buffer);
    desc = Object.getOwnPropertyDescriptor(a, "0");
    a[0] = 42;
    assert(a[0], 42);
    Object.defineProperty(a, "0", {value: 1337});
    assert(a[0], 1337);
    assert(desc.writable, true);
    assert(desc.enumerable, true);
    assert(desc.configurable, true);

    buffer = new ArrayBuffer(2).sliceToImmutable();
    a = new Uint16Array(buffer);
    desc = Object.getOwnPropertyDescriptor(a, "0");
    assert_throws(TypeError, () => { a[0] = 42; });
    assert(a[0], 0);
    assert_throws(TypeError, () => Object.defineProperty(a, "0", {value: 1337}));
    assert(a[0], 0);
    assert(desc.writable, false);
    assert(desc.enumerable, true);
    assert(desc.configurable, false);
}

test_typed_array();
console.log("ok");
