// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_suppressed_error) at 6a051e88d97c; see ../LICENSE.
// The test functions are unchanged.
import { assert, assertThrows, assertArrayEquals } from "../assert.js";

/* shared helpers of test_using.js, unchanged */
var log;

function res(name, fail) {
    return {
        [Symbol.dispose]() {
            log.push(name);
            if (fail)
                throw new Error(name);
        }
    };
}

function asyncRes(name, fail) {
    return {
        async [Symbol.asyncDispose]() {
            log.push(name);
            await null;
            log.push(name + " done");
            if (fail)
                throw new Error(name);
        }
    };
}

function catchError(f) {
    try {
        f();
    } catch (e) {
        return e;
    }
    throw Error("exception expected");
}

async function catchAsyncError(f) {
    try {
        await f();
    } catch (e) {
        return e;
    }
    throw Error("exception expected");
}

/* pending jobs are run by awaiting enough times */
async function flushJobs() {
    for (var i = 0; i < 10; i++)
        await null;
}

function test_suppressed_error() {
    var e = new SuppressedError(1, 2, "msg");
    assert(SuppressedError.length, 3);
    assert(Object.getPrototypeOf(SuppressedError), Error);
    assert(SuppressedError.prototype.name, "SuppressedError");
    assert(e.error, 1);
    assert(e.suppressed, 2);
    assert(e.message, "msg");
    assert(e.hasOwnProperty("cause"), false);
    e = SuppressedError(1, 2, undefined, { cause: 3 });
    assert(e instanceof SuppressedError, true);
    assert(e.hasOwnProperty("message"), false);
    assert(e.hasOwnProperty("cause"), false);
    assert(Object.keys(e).length, 0);
}

test_suppressed_error();
console.log("ok");
