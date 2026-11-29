// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_loops) at 6a051e88d97c; see ../LICENSE.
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

function test_loops() {
    /* for (;;) head: disposed when the loop ends */
    log = [];
    for (using h = res("h"), n = null; log.length < 2;)
        log.push("it");
    assertArrayEquals(log, ["it", "it", "h"]);

    /* for-of: disposed at the end of each iteration */
    log = [];
    for (using x of [res("x0"), null, res("x2")])
        log.push("it");
    assertArrayEquals(log, ["it", "x0", "it", "it", "x2"]);

    /* break: the resource is disposed before the iterator is closed */
    var iterable = {
        [Symbol.iterator]() {
            var i = 0;
            return {
                next() { return { value: res("v" + i++), done: false }; },
                return() { log.push("return"); return {}; },
            };
        }
    };
    log = [];
    for (using v of iterable) {
        log.push("it");
        if (log.length > 2)
            break;
    }
    assertArrayEquals(log, ["it", "v0", "it", "v1", "return"]);

    /* a non disposable value: the iterator is closed */
    log = [];
    var e = catchError(() => {
        for (using v of [res("ok"), 42])
            log.push("it");
    });
    assert(e instanceof TypeError, true);
    assertArrayEquals(log, ["it", "ok"]);

    /* each iteration has its own binding */
    log = [];
    var fns = [];
    for (using v of [res("a"), res("b")])
        fns.push(() => v);
    assert(fns[0]() !== fns[1](), true);
    assertArrayEquals(log, ["a", "b"]);
}

test_loops();
console.log("ok");
