// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_queue_microtask) at 6a051e88d97c; see ../LICENSE.
// Adapted: qjs os.setTimeout is the global setTimeout; "ok" is printed by the timer callback after its assertion.
import { assert, assert_throws, throw_error } from "./assert.js";

/* host adaptation: qjs os.setTimeout */
const os = { setTimeout(f, ms) { setTimeout(() => { f(); console.log("ok"); }, ms); } };

function test_queue_microtask()
{
    var log = [];
    assert(typeof queueMicrotask, "function");
    assert(queueMicrotask.length, 1);
    assert_throws(TypeError, () => queueMicrotask());
    assert_throws(TypeError, () => queueMicrotask({}));
    Promise.resolve().then(() => log.push("p1"));
    queueMicrotask(function() {
        log.push(this === undefined ? "m1" : "bad this");
        queueMicrotask(() => log.push("m3"));
    });
    Promise.resolve().then(() => log.push("p2"));
    assert(queueMicrotask(() => log.push("m2")), undefined);
    log.push("sync");
    os.setTimeout(() => {
        assert(log.join(), "sync,p1,m1,p2,m2,m3");
    }, 0);
}

test_queue_microtask();
