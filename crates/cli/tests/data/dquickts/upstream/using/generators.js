// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_generators) at 6a051e88d97c; see ../LICENSE.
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

function test_generators() {
    function* g() {
        using a = res("a"), b = yield 1;
        yield 2;
    }
    var it;

    log = [];
    it = g();
    it.next();
    assert(it.return(5).value, 5);
    assertArrayEquals(log, ["a"]);

    log = [];
    it = g();
    it.next();
    it.next(res("b"));
    assert(catchError(() => it.throw(new Error("t"))).message, "t");
    assertArrayEquals(log, ["b", "a"]);

    log = [];
    assertArrayEquals([...g()], [1, 2]);
    assertArrayEquals(log, ["a"]);
}

test_generators();
console.log("ok");
