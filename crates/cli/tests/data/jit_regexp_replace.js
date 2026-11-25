function check(ok, msg) { if (!ok) throw new Error(msg); }
function sub(text, re, replacement) { return text.replace(re, replacement); }
function repeat(n, text, re, replacement) {
    let result;
    for (let i = 0; i < n; ++i) result = sub(text, re, replacement);
    return result;
}

const runs = /[^\p{Letter}\p{Number}]+/gu;
runs.lastIndex = 17;
check(repeat(250, "é!!à 0--", runs, " ") === "é à 0 " && runs.lastIndex === 0, "global Latin-1 runs");
check(repeat(40, "a b c", runs, " ") === "a b c", "only identity replacements");
check(repeat(40, "a!!b  c", runs, "") === "abc", "deletion");
check(repeat(40, "!!", runs, "long") === "long", "expansion");
check(repeat(40, "a😀b", runs, ":") === "a:b", "wide input");
check(repeat(40, "  a  ", /\s+/gy, "x") === "xa  ", "sticky stops at first miss");
check(repeat(40, "baac", /a+?/g, "x") === "bxxc", "lazy atom is not a maximal run");
check(repeat(40, "xy x", /(?<a>x)(y)?/g, "$<a>:$2:$$:$&") === "x:y:$:xy x::$:x", "capture substitution");
check(repeat(40, "😀", /(?:)/gu, "!") === "!😀!", "advance empty matches by code point");
const sticky = /a/y;
sticky.lastIndex = 1;
check(repeat(1, "bab", sticky, "x") === "bxb" && sticky.lastIndex === 2, "sticky update");
check(repeat(1, "bab", sticky, "x") === "bab" && sticky.lastIndex === 0, "sticky miss");
let coercions = 0;
sticky.lastIndex = { valueOf() { ++coercions; return 1; } };
check(repeat(1, "bab", sticky, "x") === "bxb" && coercions === 1, "index coercion once");

let calls = 0;
const token = {};
try { repeat(1, "!!", runs, () => { ++calls; throw token; }); } catch (e) { check(e === token, "callback exception"); }
check(calls === 1 && runs.lastIndex === 0, "callback not replayed");
Object.defineProperty(RegExp.prototype, Symbol.replace, { configurable: true, get() {
    ++calls;
    return function (s) { return s + this.lastIndex; };
} });
try {
    runs.lastIndex = 13;
    check(repeat(1, "!!", runs, " ") === "!!13" && calls === 2, "prototype hook before reset, getter once");
} finally { delete RegExp.prototype[Symbol.replace]; }
const original = String.prototype.replace;
String.prototype.replace = () => "changed";
try { check(repeat(1, "a", runs, " ") === "changed", "method identity"); }
finally { String.prototype.replace = original; }
console.log("regexp replace ok");
