// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// x2-authored focused fixture, not from upstream: synchronous `using` declarations at run
// time. It uses the upstream assertion helpers in ../assert.js (see ../LICENSE).
import { assert, assertThrows, assertArrayEquals } from "../assert.js";

var log = [];

function res(name) {
    return { name, [Symbol.dispose]() { log.push("dispose " + name); } };
}

/* reverse declaration order at block exit, after the body */
function blockOrder() {
    {
        using a = res("a");
        using b = res("b"), c = res("c");
        log.push("body");
    }
    log.push("after");
}
blockOrder();
assertArrayEquals(log, ["body", "dispose c", "dispose b", "dispose a", "after"]);

/* the return value is computed before the disposal */
log = [];
function returns() {
    using r = res("r");
    return log.push("ret") * 10;
}
assert(returns(), 10);
assertArrayEquals(log, ["ret", "dispose r"]);

/* the binding is the resource itself and is constant */
log = [];
function binding() {
    const v = res("v");
    using u = v;
    assert(u, v);
    assertThrows(TypeError, () => { u = null; });
}
binding();
assertArrayEquals(log, ["dispose v"]);

/* disposal happens before an enclosing finally block runs */
log = [];
function withFinally() {
    try {
        using t = res("t");
        log.push("try");
    } finally {
        log.push("finally");
    }
}
withFinally();
assertArrayEquals(log, ["try", "dispose t", "finally"]);

/* an early return from a nested block disposes the inner then the outer scope */
function early(flag) {
    using outer = res("outer");
    {
        using inner = res("inner");
        if (flag)
            return "early";
    }
    log.push("late");
    return "late";
}
log = [];
assert(early(true), "early");
assertArrayEquals(log, ["dispose inner", "dispose outer"]);
log = [];
assert(early(false), "late");
assertArrayEquals(log, ["dispose inner", "late", "dispose outer"]);

/* the dispose method is called with the resource as 'this' and no arguments; its
   result is ignored; null and undefined are skipped */
var seenThis, seenArgs;
var probe = { [Symbol.dispose]() { seenThis = this; seenArgs = arguments.length; return 42; } };
assert((function () { using n = null, p = probe, u = undefined; return "r"; })(), "r");
assert(seenThis, probe);
assert(seenArgs, 0);

/* methods, arrows, static blocks and recursion each dispose their own resources */
log = [];
class Holder {
    run() { using h = res("method"); return 1; }
    static { using s = res("static"); }
}
assert(new Holder().run(), 1);
(() => { using a = res("arrow"); })();
function rec(n) {
    using r = res("rec" + n);
    if (n > 0)
        rec(n - 1);
}
rec(2);
assertArrayEquals(log, ["dispose static", "dispose method", "dispose arrow",
                        "dispose rec0", "dispose rec1", "dispose rec2"]);

/* a switch case block and a labelled block */
log = [];
switch (2) {
case 2: {
    using c = res("case");
    log.push("case body");
    break;
}
}
done: {
    using l = res("label");
    break done;
}
assertArrayEquals(log, ["case body", "dispose case", "dispose label"]);

/* Stack constructors and prototypes are separate, mutable JS objects. Patching a
   named method must not overwrite the original method under the disposal symbol. */
for (const [Ctor, method, symbol] of [
    [DisposableStack, "dispose", Symbol.dispose],
    [AsyncDisposableStack, "disposeAsync", Symbol.asyncDispose],
]) {
    const proto = Ctor.prototype;
    const s = new Ctor();
    assert(Object.getPrototypeOf(s), proto);
    assert(proto.constructor, Ctor);
    assert(s instanceof Ctor, true);
    assert(Object.prototype.toString.call(s), "[object " + Ctor.name + "]");
    const symbolMethod = Object.getOwnPropertyDescriptor(proto, symbol);
    assert(symbolMethod.value, proto[method]);
    assert(symbolMethod.enumerable, false);
    assert(symbolMethod.configurable, true);
    assert(symbolMethod.writable, true);
    const disposed = Object.getOwnPropertyDescriptor(proto, "disposed");
    assert(disposed.get.call(s), false);
    assert(disposed.set, undefined);
    const tag = Object.getOwnPropertyDescriptor(proto, Symbol.toStringTag);
    assert(tag.writable, false);
    assert(tag.configurable, true);

    Ctor.note = "static";
    proto.note = "instance";
    assert(Ctor.note, "static");
    assert(s.note, "instance");
    assert(delete Ctor.note, true);
    assert(delete proto.note, true);
    assert(s.note, undefined);
    proto[method] = function () { return this; };
    assert(s[method](), s);
    assert(proto[symbol], symbolMethod.value);
    proto[method] = symbolMethod.value;
}

console.log("ok");
