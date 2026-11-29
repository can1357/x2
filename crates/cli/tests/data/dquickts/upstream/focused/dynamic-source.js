// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// x2-authored (not from upstream): direct and indirect eval and the Function constructor:
// dynamic syntax errors, shadowed eval, lexical captures, completion values.
import { assert, assert_throws } from "../builtin/assert.js";

function test_syntax_errors()
{
    var ran = false, error = null;
    assert_throws(SyntaxError, () => eval("let x = ;"));
    assert_throws(SyntaxError, () => (0, eval)("if ("));
    assert_throws(SyntaxError, () => eval("return 1"));
    assert_throws(SyntaxError, () => eval("import x from 'y'"));
    assert_throws(SyntaxError, () => eval("let x: number = 1"));
    assert_throws(SyntaxError, () => Function("a b", "return a"));
    /* the parameters and the body must each parse alone */
    assert_throws(SyntaxError, () => Function("a) { return 1; } (function (", ""));
    assert_throws(SyntaxError, () => Function("/*", "*/ return 1"));
    assert_throws(SyntaxError, () => Function("", "}); (function () {"));
    /* nothing runs before the whole source compiles */
    try {
        eval("ran = true; )");
    } catch (e) {
        error = e;
    }
    assert(ran, false);
    assert(error instanceof SyntaxError);
    assert(error.name, "SyntaxError");
}

function test_shadowed_eval()
{
    var seen = [];
    var fake = function (source) { seen.push(source); return "fake"; };
    /* `eval` bound by a parameter (Function bodies may bind it) is an ordinary call */
    assert(Function("eval", "return eval('1 + 1')")(fake), "fake");
    /* a replaced global `eval` is called like any function */
    var real = globalThis.eval;
    globalThis.eval = fake;
    try {
        const local = 1;
        assert(eval("local"), "fake");
    } finally {
        globalThis.eval = real;
    }
    assert(seen.join(), "1 + 1,local");
    /* only a call of the plain name is direct */
    const x = "inner";
    var alias = eval;
    var o = { eval: eval };
    assert(eval("x"), "inner");
    assert(alias("typeof x"), "undefined");
    assert((0, eval)("typeof x"), "undefined");
    assert(eval?.("typeof x"), "undefined");
    assert(o.eval("typeof x"), "undefined");
}

function test_direct_captures()
{
    function counter() {
        let n = 0;
        eval("n += 1");
        eval("n += 1");
        return n;
    }
    function late() {
        let v = 1;
        const get = eval("() => v");
        v = 5;
        return get();
    }
    function tdz() {
        try {
            eval("later");
        } catch (e) {
            return e instanceof ReferenceError;
        }
        let later = 1;
        return false;
    }
    function nested() {
        let a = 1;
        return eval("let b = 2; eval('a + b')");
    }
    function receiver() {
        return eval("arguments.length + this.k");
    }
    class A { m() { return "A"; } }
    class B extends A { m() { return eval("super.m()") + "B"; } }
    assert(counter(), 2);
    assert(late(), 5);
    assert(tdz(), true);
    assert(nested(), 3);
    assert(receiver.call({ k: 10 }, 1, 2), 12);
    assert(new B().m(), "AB");
    /* strict eval code keeps its declarations */
    assert(eval("var inner = 1; let lexical = 2; inner + lexical"), 3);
    assert(typeof inner, "undefined");
}

function test_global_code()
{
    (0, eval)("var dynamicGlobal = 42; function dynamicFunction() { return 7; }");
    assert(globalThis.dynamicGlobal, 42);
    assert(globalThis.dynamicFunction(), 7);
    (0, eval)("let dynamicLexical = 1");
    assert(typeof globalThis.dynamicLexical, "undefined");
    (0, eval)("'use strict'; var dynamicStrict = 1");
    assert(typeof globalThis.dynamicStrict, "undefined");
    assert((0, eval)("this") === globalThis);
}

function test_completion_values()
{
    var object = {};
    assert(eval(), undefined);
    assert(eval(object) === object);
    assert(eval(1, 2), 1);
    assert(eval(""), undefined);
    assert(eval("1; if (true) {}"), undefined);
    assert(eval("1; var y = 2;"), 1);
    assert(eval("1; function g() {}"), 1);
    assert(eval("2; try { 3 } finally { 4 }"), 3);
    assert(eval("5; do { 6; break; } while (true)"), 6);
    assert(eval("7; while (false);"), undefined);
    assert(eval("L: { 8; break L; }"), 8);
    assert(eval("switch (1) { case 1: 9; }"), 9);
    assert(eval("(function () {})").name, "");
}

function test_function_constructor()
{
    var f = new Function("a", "b = 2", "return a + b");
    assert(f(1), 3);
    assert(f.name, "anonymous");
    assert(Function("return typeof anonymous")(), "undefined");
    assert(Function()(), undefined);
    assert(Function("a, b", "return a * b")(3, 4), 12);
}

test_syntax_errors();
test_shadowed_eval();
test_direct_captures();
test_global_code();
test_completion_values();
test_function_constructor();
console.log("ok");
