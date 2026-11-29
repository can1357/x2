// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_iterators) at 6a051e88d97c; see ../LICENSE.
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

async function test_iterators() {
    var called = 0, args;
    var it = Object.create(Iterator.prototype);
    assert(it[Symbol.dispose](), undefined);
    it.return = function () { called++; args = arguments.length; return 1; };
    assert(it[Symbol.dispose](), undefined);
    assert(called, 1);
    assert(args, 0);
    log = [];
    (function () {
        using g = (function* () { try { yield 1; } finally { log.push("closed"); } })();
        g.next();
    })();
    assertArrayEquals(log, ["closed"]);

    var AsyncIteratorPrototype =
        Object.getPrototypeOf(Object.getPrototypeOf((async function* () {}).prototype));
    var ait = Object.create(AsyncIteratorPrototype);
    assert(await ait[Symbol.asyncDispose](), undefined);
    ait.return = async function () { called++; return 5; };
    assert(await ait[Symbol.asyncDispose](), undefined);
    assert(called, 2);
    ait.return = function () { throw new Error("ret"); };
    assert((await catchAsyncError(() => ait[Symbol.asyncDispose]())).message, "ret");
}

await test_iterators();
console.log("ok");
