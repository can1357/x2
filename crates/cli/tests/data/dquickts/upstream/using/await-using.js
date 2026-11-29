// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_await_using) at 6a051e88d97c; see ../LICENSE.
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

/* the disposals of 'await using' are awaited; 'log' and the order of
   the jobs prove the number of Awaits */
async function test_await_using() {
    var p, e;

    log = [];
    p = (async function () {
        await using a = asyncRes("a"), b = res("b"), n = null;
        using c = res("c");
        log.push("body");
    })();
    log.push("sync");
    await p;
    /* c is a sync disposal; b falls back to Symbol.dispose: its result
       is not awaited but its disposal is */
    assertArrayEquals(log, ["body", "c", "b", "sync", "a", "a done"]);

    /* null or undefined values: one Await at the end */
    async function nulls() {
        {
            await using x = null, y = undefined;
        }
        log.push("after");
    }
    log = [];
    p = nulls();
    log.push("sync");
    Promise.resolve().then(() => log.push("t1")).then(() => log.push("t2"));
    await p;
    await flushJobs();
    assertArrayEquals(log, ["sync", "after", "t1", "t2"]);

    /* not awaited if the declaration is not evaluated */
    async function notEvaluated() {
        {
            if (log.length >= 0)
                return log.push("return");
            await using x = null;
        }
    }
    log = [];
    p = notEvaluated();
    log.push("sync");
    Promise.resolve().then(() => log.push("t1"));
    await p;
    assertArrayEquals(log, ["return", "sync", "t1"]);

    /* a sync disposal after a null 'await using' awaits first */
    async function syncAfterNull() {
        using s = res("s");
        await using n = null;
        log.push("body");
    }
    log = [];
    p = syncAfterNull();
    log.push("sync");
    await p;
    assertArrayEquals(log, ["body", "sync", "s"]);

    /* the result of a Symbol.dispose fallback is not awaited */
    var thenCalls = 0;
    log = [];
    await (async function () {
        await using x = { [Symbol.dispose]() { return { then() { thenCalls++; } }; } };
    })();
    assert(thenCalls, 0);

    /* errors and rejections are merged */
    log = [];
    e = await catchAsyncError(async () => {
        await using a = asyncRes("a", true), b = res("b", true);
        throw new Error("body");
    });
    assert(e instanceof SuppressedError, true);
    assert(e.error.message, "a");
    assert(e.suppressed.error.message, "b");
    assert(e.suppressed.suppressed.message, "body");

    /* for-of, for await and async generators */
    log = [];
    for (await using x of [asyncRes("x0"), null])
        log.push("it");
    for await (using y of [res("y0")])
        log.push("it");
    assertArrayEquals(log, ["it", "x0", "x0 done", "it", "it", "y0"]);

    async function* ag() {
        await using a = asyncRes("ag");
        yield 1;
        yield 2;
    }
    log = [];
    var it = ag();
    await it.next();
    assert((await it.return(3)).value, 3);
    assertArrayEquals(log, ["ag", "ag done"]);

    /* module top level */
    globalThis.usingModuleLog = [];
    var m = await import("./fixture_using_module.js");
    assert(m.value, "module body");
    assertArrayEquals(globalThis.usingModuleLog,
                      ["module body", "dispose b", "dispose a"]);
    e = await catchAsyncError(() => import("./fixture_using_export.js"));
    assert(e instanceof SyntaxError, true);
}

await test_await_using();
console.log("ok");
