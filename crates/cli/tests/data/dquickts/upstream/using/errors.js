// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_errors) at 6a051e88d97c; see ../LICENSE.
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

function test_errors() {
    var e;

    /* the exception of the body is kept */
    log = [];
    e = catchError(() => {
        using a = res("a");
        throw new RangeError("body");
    });
    assert(e instanceof RangeError, true);
    assertArrayEquals(log, ["a"]);

    /* a disposal error is thrown as is */
    log = [];
    e = catchError(() => {
        using a = res("a"), b = res("b", true);
        return 1;
    });
    assert(e.message, "b");
    assertArrayEquals(log, ["b", "a"]);

    /* several errors: SuppressedError(new error, previous error) */
    log = [];
    e = catchError(() => {
        using a = res("a", true), b = res("b"), c = res("c", true);
        throw new Error("body");
    });
    assertArrayEquals(log, ["c", "b", "a"]);
    assert(e instanceof SuppressedError, true);
    assert(e.error.message, "a");
    assert(e.suppressed instanceof SuppressedError, true);
    assert(e.suppressed.error.message, "c");
    assert(e.suppressed.suppressed.message, "body");
    assert(Object.getOwnPropertyDescriptor(e, "error").enumerable, false);
    assert(e.hasOwnProperty("message"), false);

    /* the previous bindings are disposed if an initializer throws */
    log = [];
    e = catchError(() => {
        using a = res("a"), b = (() => { throw new Error("init"); })();
        log.push("not reached");
    });
    assert(e.message, "init");
    assertArrayEquals(log, ["a"]);

    /* a disposal error replaces a pending return */
    function f() {
        using a = res("a", true);
        return "ret";
    }
    log = [];
    assert(catchError(f).message, "a");

    /* the dispose method is checked and read once, at the declaration */
    var reads = 0, o = {};
    Object.defineProperty(o, Symbol.dispose, {
        get() { reads++; return () => log.push("got"); }
    });
    log = [];
    (function () { using x = o; log.push("body"); })();
    assert(reads, 1);
    assertArrayEquals(log, ["body", "got"]);
    for (var v of [42, "str", {}, { [Symbol.dispose]: 1 },
                   { [Symbol.asyncDispose]() {} }]) {
        log = [];
        e = catchError(() => { using x = v; log.push("body"); });
        assert(e instanceof TypeError, true);
        assertArrayEquals(log, []);
    }

    /* the SuppressedError is created from the intrinsic */
    var save = SuppressedError.prototype.constructor;
    SuppressedError.prototype.constructor = function () { throw Error("hijacked"); };
    e = catchError(() => {
        using a = res("a", true), b = res("b", true);
    });
    SuppressedError.prototype.constructor = save;
    assert(e instanceof SuppressedError, true);
    assert(e.error.message, "a");
}

test_errors();
console.log("ok");
