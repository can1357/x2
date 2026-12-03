// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_symbol_strict_equal.out
// `===` and `!==` with a Symbol operand in traces: identity decides once one side is
// guarded to be a Symbol. The guards fail when the other side becomes another Symbol, a
// string, a number, `undefined` or an object, and when the Symbol side stops being one.
"use strict";
const token = Symbol("token");
const other = Symbol("token");
const registered = Symbol.for("token");
class Guarded {
    constructor(given) {
        if (given !== token) throw new TypeError("Illegal constructor");
        this.ok = true;
    }
}
function make(given) {
    try { return new Guarded(given).ok ? 1 : 0; } catch (error) { return error instanceof TypeError ? 100 : -1; }
}
function same(a, b) { return a === b ? 1 : 0; }
function differ(a, b) { return a !== b ? 1 : 0; }
function isIterator(key) { return key === Symbol.iterator; }
function run(label, values, n) {
    let made = 0, eq = 0, ne = 0, left = 0, iter = 0;
    for (let i = 0; i < n; i++) {
        const value = values[i % values.length];
        made += make(value);
        eq += same(value, token);
        ne += differ(value, token);
        left += same(token, value) + differ(other, value);
        iter += isIterator(value) ? 1 : 0;
    }
    console.log(label, made, eq, ne, left, iter);
}
run("same", [token], 400);
run("other symbol", [token, other], 400);
run("registered", [registered, Symbol.for("token"), token], 400);
run("well-known", [Symbol.iterator, token, Symbol.asyncIterator], 400);
run("string", [token, "token", token.description], 400);
run("number", [token, 1, 1.5, NaN, 2 ** 40], 400);
run("nullish", [token, undefined, null], 400);
run("object", [token, {}, [], Object(token), () => token, true, 10n], 400);
run("none a symbol", ["token", "tok" + "en", 3, 3, NaN, NaN, undefined], 400);
// Two strings at a site trained on Symbols compare by content, two NaNs differ.
function pair(a, b) { return (a === b ? 1 : 0) + (a !== b ? 10 : 0); }
function pairs(list, n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const [a, b] = list[i % list.length];
        total += pair(a, b);
    }
    return total;
}
console.log("pairs", pairs([[token, token]], 400), pairs([[token, token], [other, token]], 400),
    pairs([[token, token], ["ab", "a" + String.fromCharCode(98)], [NaN, NaN], [0, -0], [token, other]], 400));
