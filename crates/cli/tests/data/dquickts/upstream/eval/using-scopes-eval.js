// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_scopes, eval case) at 6a051e88d97c; see ../LICENSE.
// Adapted: extracted from test_scopes; the rest is ../using/scopes.js.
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

function test_scopes_eval() {
    /* resources created by eval code in a block */
    log = [];
    eval("{ using e = res('eval'); log.push('eval body'); }");
    assertArrayEquals(log, ["eval body", "eval"]);
}

test_scopes_eval();
console.log("ok");
