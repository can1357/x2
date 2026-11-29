// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_disposable_stack) at 6a051e88d97c; see ../LICENSE.
// Adapted: std.gc() is py:gc collect().
import { assert, assertThrows, assertArrayEquals } from "../assert.js";
import { collect } from "py:gc";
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

function test_disposable_stack() {
    var s, s2, e;

    assert(DisposableStack.length, 0);
    assertThrows(TypeError, () => DisposableStack());
    s = new DisposableStack();
    assert(Object.prototype.toString.call(s), "[object DisposableStack]");
    assert(DisposableStack.prototype[Symbol.dispose], DisposableStack.prototype.dispose);

    log = [];
    var v = res("use");
    assert(s.use(v), v);
    assert(s.use(null), null);
    assert(s.adopt(7, (x) => log.push("adopt " + x)), 7);
    assert(s.defer(function () { log.push("defer " + this); }), undefined);
    assertThrows(TypeError, () => s.use(1));
    assertThrows(TypeError, () => s.use({}));
    assertThrows(TypeError, () => s.adopt(1, 2));
    assertThrows(TypeError, () => s.defer({}));
    assert(s.disposed, false);
    assert(s.dispose(), undefined);
    assertArrayEquals(log, ["defer undefined", "adopt 7", "use"]);
    assert(s.disposed, true);
    assert(s.dispose(), undefined);
    assertThrows(ReferenceError, () => s.use(null));
    assertThrows(ReferenceError, () => s.defer(() => {}));
    assertThrows(ReferenceError, () => s.move());
    assertThrows(TypeError, () => DisposableStack.prototype.dispose.call({}));

    /* move() */
    log = [];
    s = new DisposableStack();
    s.use(res("a"));
    s2 = s.move();
    assert(s.disposed, true);
    assert(Object.getPrototypeOf(s2), DisposableStack.prototype);
    class Sub extends DisposableStack {}
    assert(Object.getPrototypeOf(new Sub().move()), DisposableStack.prototype);
    s.dispose();
    assertArrayEquals(log, []);
    s2.dispose();
    assertArrayEquals(log, ["a"]);

    /* errors */
    log = [];
    s = new DisposableStack();
    s.use(res("a", true));
    s.use(res("b", true));
    e = catchError(() => s.dispose());
    assert(e instanceof SuppressedError, true);
    assert(e.error.message, "a");
    assert(e.suppressed.message, "b");

    /* the stack cannot be used by its disposers */
    log = [];
    s = new DisposableStack();
    s.defer(() => {
        assertThrows(ReferenceError, () => s.use(res("late")));
        assert(s.dispose(), undefined);
        log.push("reentrant");
    });
    s.dispose();
    assertArrayEquals(log, ["reentrant"]);

    /* a GC while disposing: the disposed resources are released */
    s = new DisposableStack();
    s.adopt({}, () => { std.gc(); });
    s.use({ [Symbol.dispose]() {} });
    s.dispose();

    /* with 'using' */
    log = [];
    (function () {
        using stack = new DisposableStack();
        stack.defer(() => log.push("deferred"));
        log.push("body");
    })();
    assertArrayEquals(log, ["body", "deferred"]);
}

test_disposable_stack();
console.log("ok");
