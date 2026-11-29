// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: 45188 297 298 299
// STDOUT: 297 true true true
// STDOUT: inherited true false
// STDOUT: undefined false
// STDOUT: true false undefined 5
// STDOUT: 1 true
// STDOUT: TypeError
// STDOUT: 1
// STDOUT: false true false false
// STDOUT: TypeError
// STDOUT: TypeError
// STDOUT: TypeError
// STDOUT: true false true true
// STDOUT: undefined undefined a b € é
const ks = ["alpha", "beta", "gamma"], gone = ["delta", "eps", "zeta"];
function get(o, k) { return o[k]; }
function set(o, k, v) { o[k] = v; }
function has(k, o) { return k in o; }
function at(s, i) { return s[i]; }
const o = {alpha: 1, beta: 2, gamma: 3};
let n = 0;
for (let i = 0; i < 300; i++) {
    set(o, ks[i % 3], i);
    n += get(o, ks[i % 3]) + has(ks[i % 3], o) + has(gone[i % 3], o) + (at("abcdefgh", i & 7) === "c");
}
console.log(n, o.alpha, o.beta, o.gamma);
const built = ["al", "pha"].join("");
console.log(get(o, built), has(built, o), get(o, "toString") === Object.prototype.toString, has("toString", o));
Object.defineProperty(Object.prototype, "delta", {get() { return "inherited"; }, configurable: true});
console.log(get(o, "delta"), has("delta", o), has("eps", o));
delete Object.prototype.delta;
console.log(get(o, "delta"), has("delta", o));
o.extra = 5; delete o.beta;
console.log(has("extra", o), has("beta", o), get(o, "beta"), get(o, "extra"));
set(o, "beta", {v: 1}); set(o, "gamma", -0);
console.log(get(o, "beta").v, Object.is(get(o, "gamma"), -0));
const frozen = Object.freeze({alpha: 1});
try { set(frozen, "alpha", 2); } catch (e) { console.log(e.constructor.name); }
console.log(get(frozen, "alpha"));
const proxy = new Proxy({alpha: 1}, {has(t, k) { return k === "beta"; }});
console.log(has("alpha", proxy), has("beta", proxy), has("x", Object.create(null)), has("x", globalThis));
for (const bad of [null, "str", 3]) {
    try { has("x", bad); } catch (e) { console.log(e.constructor.name); }
}
console.log(has(0, [1]), has(1, [1, , 3]), has("length", [1]), has(Symbol.iterator, []));
console.log(at("abc", 3), at("abc", -1), at("abc", -0), at("abc", "1"), at("a\u20acb", 1), at("\xe9t\xe9", 0));
