// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_scopes) at 6a051e88d97c; see ../LICENSE.
// Adapted: the direct-eval case moved to ../eval/using-scopes-eval.js.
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

function test_scopes() {
    function f() {
        using a = res("a"), n = null, u = undefined;
        {
            using b = res("b");
            log.push("block");
        }
        using c = res("c");
        log.push("body");
        return log.push("return");
    }
    log = [];
    assert(f(), 4);
    assertArrayEquals(log, ["block", "b", "body", "return", "c", "a"]);

    /* the binding is a constant visible to closures */
    log = [];
    (function () {
        using x = res("x");
        var get = () => x;
        assert(get(), x);
        assertThrows(TypeError, () => { x = 1; });
    })();
    assertArrayEquals(log, ["x"]);

    /* break, continue and labelled break */
    log = [];
    for (var i = 0; i < 3; i++) {
        using r = res("r" + i);
        if (i == 0)
            continue;
        log.push("break");
        break;
    }
    assertArrayEquals(log, ["r0", "break", "r1"]);
    log = [];
    outer: {
        using a = res("a");
        for (;;) {
            using b = res("b");
            break outer;
        }
    }
    assertArrayEquals(log, ["b", "a"]);

    /* switch case: in a nested block */
    log = [];
    switch (1) {
    case 1: {
        using s = res("s");
        log.push("case");
    }
    }
    assertArrayEquals(log, ["case", "s"]);

    /* class static block */
    log = [];
    class C {
        static {
            using s = res("static");
            log.push("init");
        }
    }
    assertArrayEquals(log, ["init", "static"]);


    /* resources created by eval code: see ../eval/using-scopes-eval.js */
}

test_scopes();
console.log("ok");
