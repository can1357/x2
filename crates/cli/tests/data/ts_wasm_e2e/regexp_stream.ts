// RUN: %s
// STDOUT: regexp_stream.out

function check(ok: boolean, label: string) { if (!ok) throw new Error(label); }
check(typeof RegExp.prototype.stream === "function", "prototype");
const re = /foo$/g;
re.lastIndex = 10;
const a = re.stream(), b = re.stream();
check(!a.matched && a.push("xff") === undefined, "initial state and push return");
a.push("oo");
check(a.matched && !b.matched && re.lastIndex === 10, "independent unanchored streams");
a.push("");
check(a.matched, "empty chunk");
a.push("x");
check(!a.matched, "end assertion invalidated");

const sticky = /ab/y;
sticky.lastIndex = 7;
const atZero = sticky.stream(), notAtZero = sticky.stream();
atZero.push("a");
atZero.push({ toString() { return "b"; } });
notAtZero.push("xab");
check(atZero.matched && !notAtZero.matched && sticky.lastIndex === 7, "sticky from zero");

for (const flags of ["u", "v"]) {
    const pair = new RegExp("^😀$", flags).stream();
    const high = new RegExp("^\\ud83d$", flags).stream();
    for (const state of [pair, high]) state.push("\ud83d");
    check(!pair.matched && high.matched, "provisional lone surrogate " + flags);
    for (const state of [pair, high]) { state.push(""); state.push("\ude00"); }
    check(pair.matched && !high.matched, "completed pair " + flags);
}
const raw = /^..$/.stream();
raw.push("\ud83d");
check(!raw.matched, "one raw unit");
raw.push("\ude00");
check(raw.matched, "two raw units");
const reentrant = /^ab$/.stream();
reentrant.push({ toString() { reentrant.push("a"); return "b"; } });
check(reentrant.matched, "reentrant ToString");

for (const rx of [/(a)\1/, /(?=a)a/, /(?<=a+)b/]) check(rx.stream() === undefined, rx.source);
check(/(?<=(a+))b/.exec("aab")[1] === "aa", "capturing lookbehind fallback");
check(/(ä)\1/iu.test("äÄ"), "folded backreference fallback");
console.log("stream ok");
