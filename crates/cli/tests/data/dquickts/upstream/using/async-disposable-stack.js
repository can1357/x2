// RUN: --jit=off --baseline=off --gc-verify %s
// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_async_disposable_stack) at 6a051e88d97c; see ../LICENSE.
// Adapted: std.gc() is py:gc collect().
// Adapted: a scoped GC allocation threshold of one replaces QuickJS's Error.prepareStackTrace
// hook, so the collector still runs during SuppressedError construction.
import { assert, assertThrows, assertArrayEquals } from "../assert.js";
import { collect, get_threshold, set_threshold } from "py:gc";
/* host adaptation: qjs std.gc() is the x2 collector */
const std = { gc() { collect(); } };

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

async function test_async_disposable_stack() {
    var s, e, p;

    assertThrows(TypeError, () => AsyncDisposableStack());
    s = new AsyncDisposableStack();
    assert(AsyncDisposableStack.prototype[Symbol.asyncDispose],
           AsyncDisposableStack.prototype.disposeAsync);

    /* each disposal is awaited before the next one */
    log = [];
    s.use(asyncRes("a"));
    s.use(res("b"));
    s.defer(async () => { log.push("defer"); });
    s.adopt(3, async (x) => { log.push("adopt " + x); });
    p = s.disposeAsync();
    log.push("sync");
    assert(await p, undefined);
    assertArrayEquals(log, ["adopt 3", "sync", "defer", "b", "a", "a done"]);
    assert(s.disposed, true);
    assert(await s.disposeAsync(), undefined);
    assertThrows(ReferenceError, () => s.use(null));

    /* a null value is awaited */
    s = new AsyncDisposableStack();
    s.use(null);
    log = [];
    p = s.disposeAsync().then(() => log.push("disposed"));
    Promise.resolve().then(() => log.push("t1")).then(() => log.push("t2"));
    await p;
    await flushJobs();
    assertArrayEquals(log, ["t1", "disposed", "t2"]);

    /* errors and rejections */
    s = new AsyncDisposableStack();
    s.use(asyncRes("a", true));
    s.defer(() => { throw new Error("b"); });
    log = [];
    e = await catchAsyncError(() => s.disposeAsync());
    assert(e instanceof SuppressedError, true);
    assert(e.error.message, "a");
    assert(e.suppressed.message, "b");
    e = await catchAsyncError(() => AsyncDisposableStack.prototype.disposeAsync.call({}));
    assert(e instanceof TypeError, true);

    /* move() during a disposal, second call */
    s = new AsyncDisposableStack();
    s.use(asyncRes("a"));
    log = [];
    p = s.disposeAsync();
    assertThrows(ReferenceError, () => s.move());
    await s.disposeAsync();
    await p;
    assertArrayEquals(log, ["a", "a done"]);

    /* the awaits do not use the patchable Promise.prototype.then */
    var then = Promise.prototype.then, thenCalls = 0;
    Promise.prototype.then = function (f, r) {
        thenCalls++;
        return then.call(this, f, r);
    };
    s = new AsyncDisposableStack();
    s.use(undefined);
    s.defer(() => {});
    s.disposeAsync();
    Promise.prototype.then = then;
    assert(thenCalls, 0);
    std.gc();
    await flushJobs();

    /* GC stress during SuppressedError construction sees the pending error once */
    s = new AsyncDisposableStack();
    s.defer(() => { throw { a: 1 }; });
    s.defer(() => { throw { b: 2 }; });
    s.defer(() => { throw { c: 3 }; });
    const threshold = get_threshold();
    set_threshold(1, 1);
    try {
        e = await catchAsyncError(() => s.disposeAsync());
    } finally {
        set_threshold(...threshold);
    }
    std.gc();
    assert(e.error.a, 1);
    assert(e.suppressed.error.b, 2);
    assert(e.suppressed.suppressed.c, 3);
}

await test_async_disposable_stack();
console.log("ok");
