// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_regexp_replace.js.out

function check(ok, msg) { if (!ok) throw new Error(msg); }
function sub(text, re, replacement) { return text.replace(re, replacement); }
function repeat(n, text, re, replacement) {
    let result;
    for (let i = 0; i < n; ++i) result = sub(text, re, replacement);
    return result;
}

function literalObjects(n) {
    const kept = [];
    for (let i = 0; i < n; i++) {
        const r = /([a-z]+)/gi;
        check(r.lastIndex === 0 && r.source === "([a-z]+)" && r.flags === "gi", "fresh regexp fields");
        r.lastIndex = 1;
        check(r.exec("0Ab")[1] === "Ab" && r.lastIndex === 3, "shared compiled program");
        kept.push(r);
    }
    kept[0].lastIndex = 7;
    check(kept[n - 1] !== kept[0] && kept[n - 1].lastIndex === 3, "independent regexp identity");
}
literalObjects(160);
function literalMatch(text, keep) {
    const re = /(?<letter>[a-z])(x)?/di;
    const m = text.match(re);
    if (keep) return [re, m];
    return m ? m[1] : null;
}
for (let i = 0; i < 150; i++) check(literalMatch("0Ax", false) === "A", "fresh literal match");
check(literalMatch("00", false) === null, "fresh literal miss");
const [keptRe, got] = literalMatch("0Z", true);
check(keptRe.lastIndex === 0 && keptRe.flags === "di" && got[1] === "Z" && got[2] === undefined
    && got.index === 1 && got.input === "0Z" && got.groups.letter === "Z"
    && got.indices[1][0] === 1 && got.indices[1][1] === 2, "literal and match array on exit");
let indexReads = 0;
const observedIndex = {valueOf() { ++indexReads; return 0; }};
for (let i = 0; i < 40; ++i) {
    const re = /(x)/;
    re.lastIndex = observedIndex;
    check("x".match(re)[1] === "x", "nonfresh literal still coerces lastIndex");
}
check(indexReads === 40, "one coercion per match");
Object.defineProperty(RegExp.prototype, Symbol.match, {configurable: true, value() { return ["hook", "overridden"]; }});
try { check(literalMatch("0Ax", false) === "overridden", "fresh literal checked the protocol"); }
finally { delete RegExp.prototype[Symbol.match]; }
function literalDelete(s, keep) {
    const re = /[^a-z]+/gi;
    const result = s.replace(re, "");
    return keep ? [re, result] : result;
}
for (let i = 0; i < 160; ++i) check(literalDelete("a .ÄA", false) === "aA", "fresh literal deletion");
check(literalDelete("A😀b", false) === "Ab", "wide deletion side exit");
check(literalDelete("a!".repeat(40), false) === "a".repeat(40), "long deletion side exit");
const [keptDelete, keptText] = literalDelete("A-b", true);
check(keptText === "Ab" && keptDelete.flags === "gi" && keptDelete.lastIndex === 0, "escaped global literal");
Object.defineProperty(RegExp.prototype, Symbol.replace, {configurable: true, value() { return "hook"; }});
try { check(literalDelete("a!", false) === "hook", "replace override after recording"); }
finally { delete RegExp.prototype[Symbol.replace]; }
const runs = /[^\p{Letter}\p{Number}]+/gu;
runs.lastIndex = 17;
check(repeat(250, "é!!à 0--", runs, " ") === "é à 0 " && runs.lastIndex === 0, "global Latin-1 runs");
check(repeat(40, "a b c", runs, " ") === "a b c", "only identity replacements");
check(repeat(40, "a!!b  c", runs, "") === "abc", "deletion");
check(sub("!".repeat(64), runs, "") === "", "delete every bit");
check(sub("!é".repeat(32), runs, "") === "é".repeat(32), "compact 32 disjoint runs");
check(sub("é!".repeat(32), /!+/gy, "") === "é!".repeat(32), "sticky deletion stops at initial miss");
check(sub("!z".repeat(33), runs, "") === "z".repeat(33), "long deletion fallback");
check(sub("a".repeat(62) + "!é", runs, "") === "a".repeat(62) + "é", "retained Latin-1 tail");
check(sub("!".repeat(63) + "x", /!*/gy, "") === "x", "empty sticky match at the last byte");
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
