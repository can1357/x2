// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// x2-authored focused fixture, not from upstream: exceptions through `using` and
// `await using` declarations. It uses the upstream assertion helpers in ../assert.js
// (see ../LICENSE).
import { assert, assertArrayEquals } from "../assert.js";

var log = [];

function res(name, fail) {
    return {
        [Symbol.dispose]() {
            log.push(name);
            if (fail)
                throw new Error(fail);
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

var e;

/* a body error passes through unchanged when the disposals succeed */
log = [];
var body = new TypeError("body");
e = catchError(() => { using a = res("a"), b = res("b"); throw body; });
assert(e, body);
assertArrayEquals(log, ["b", "a"]);

/* a disposal error without a body error is thrown as is; the others still run */
log = [];
e = catchError(() => { using a = res("a"), b = res("b", "bad b"), c = res("c"); });
assert(e.message, "bad b");
assert(e instanceof SuppressedError, false);
assertArrayEquals(log, ["c", "b", "a"]);

/* a disposal error with a body error: SuppressedError(disposal error, body error) */
log = [];
e = catchError(() => { using a = res("a", "dispose a"); throw new RangeError("body"); });
assert(e instanceof SuppressedError, true);
assert(e.error.message, "dispose a");
assert(e.suppressed instanceof RangeError, true);
assert(e.suppressed.message, "body");

/* a disposal error replaces a return value */
log = [];
e = catchError(() => { using a = res("a", "dispose a"); return 1; });
assert(e.message, "dispose a");

/* thrown values that are not errors are kept as they are */
e = catchError(() => {
    using a = { [Symbol.dispose]() { throw 42; } };
    throw "body";
});
assert(e instanceof SuppressedError, true);
assert(e.error, 42);
assert(e.suppressed, "body");

/* a catch clause sees the SuppressedError; finally runs after the disposal */
log = [];
(function () {
    try {
        using a = res("a", "dispose a");
        throw new Error("body");
    } catch (err) {
        log.push("catch " + (err instanceof SuppressedError) + " " +
                 err.error.message + " " + err.suppressed.message);
    } finally {
        log.push("finally");
    }
})();
assertArrayEquals(log, ["a", "catch true dispose a body", "finally"]);

/* a value without a dispose method: TypeError at the declaration, the earlier
   resources are disposed, the rest of the block does not run */
log = [];
e = catchError(() => { using a = res("a"); using b = {}; log.push("unreachable"); });
assert(e instanceof TypeError, true);
assertArrayEquals(log, ["a"]);

/* an error in one loop iteration disposes that iteration's resource, then propagates */
log = [];
e = catchError(() => {
    for (using x of [res("x0"), res("x1"), res("x2")]) {
        if (log.length == 2)
            throw new Error("iteration");
        log.push("body");
    }
});
assert(e.message, "iteration");
assertArrayEquals(log, ["body", "x0", "x1"]);

/* async: a rejected disposal rejects the function */
e = await catchAsyncError(async () => {
    await using a = { async [Symbol.asyncDispose]() { throw new RangeError("async a"); } };
});
assert(e instanceof RangeError, true);
assert(e.message, "async a");

/* async: a body error and a rejected disposal are merged */
e = await catchAsyncError(async () => {
    await using a = { async [Symbol.asyncDispose]() { await null; throw new Error("async a"); } };
    await null;
    throw new Error("async body");
});
assert(e instanceof SuppressedError, true);
assert(e.error.message, "async a");
assert(e.suppressed.message, "async body");

/* async: a sync disposal error of a Symbol.dispose fallback rejects too */
log = [];
e = await catchAsyncError(async () => {
    await using a = res("fallback", "fallback failed");
});
assert(e.message, "fallback failed");
assertArrayEquals(log, ["fallback"]);

/* These are ordinary own data properties, not aliases to hidden exception slots. */
e = new SuppressedError(1, 2, "message");
assert(Object.getPrototypeOf(SuppressedError.prototype), Error.prototype);
for (const key of ["message", "error", "suppressed"]) {
    const d = Object.getOwnPropertyDescriptor(e, key);
    assert(d.enumerable, false);
    assert(d.writable, true);
    assert(d.configurable, true);
    assert(Reflect.ownKeys(e).includes(key), true);
}
assert(delete e.message, true);
assert(Object.hasOwn(e, "message"), false);
assert(e.message, "");
assert(delete e.suppressed, true);
assert(e.suppressed, undefined);
e.suppressed = 3;
assertArrayEquals(Object.keys(e), ["suppressed"]);
Object.defineProperty(e, "error", { get() { return this.suppressed; } });
assert(e.error, 3);
Object.freeze(e);
assert(Reflect.deleteProperty(e, "error"), false);
assert(Reflect.set(e, "suppressed", 4), false);
assert(Reflect.defineProperty(e, "error", { value: 5 }), false);
assert(e.error, 3);

console.log("ok");
