// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_using.js (test_syntax, valid sources) at 6a051e88d97c; see ../LICENSE.
// Adapted: upstream evaluates each source with std.evalScript (a sloppy script) and asserts
// its completion value. This module runs each source inside a function and returns that
// value. Two sources assign the undeclared `using` (an implicit global in a sloppy script), so
// they declare it here. The `using\nx` case checks with global getters that both expression
// statements run, in order. A completion value cannot be observed in module code.
// The assertSyntaxError sources are compile-error cases in dquickts_conformance.rs.
// Not ported (needs a script goal): "(function () { using await = null; using yield = null;
// return 1; })()" (await and yield are reserved in module code) and "using x = null;".
import { assert } from "../assert.js";

function test_syntax() {
    /* 'using' is a contextual keyword */
    /* std.evalScript("var using = [10]; using[0]") */
    assert((function () { var using = [10]; return using[0]; })(), 10);

    /* std.evalScript("var using = 1, x = 2; using\nx"): two expression statements */
    var seen = [];
    Object.defineProperty(globalThis, "using", { get() { seen.push("using"); return 1; }, configurable: true });
    Object.defineProperty(globalThis, "x", { get() { seen.push("x"); return 2; }, configurable: true });
    using
    x
    assert(seen.join(), "using,x");
    delete globalThis.using;
    delete globalThis.x;

    /* std.evalScript("var r = []; for (using in { a: 1 }) r.push(using); for (using of [2]) r.push(using); r.join()") */
    assert((function () {
        var using, r = []; for (using in { a: 1 }) r.push(using); for (using of [2]) r.push(using); return r.join();
    })(), "a,2");

    assert((function () { for (using of = null; ;) return 1; })(), 1);
    assert((function () { let using = 3; return using; })(), 3);
    /* 'await using' expression followed by 'x' */
    assert(typeof (async function () { await using
x; }), "function");
}

test_syntax();
console.log("ok");
