// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_shape_split_join_units.out

// String.prototype.split with a literal separator and Array.prototype.join over strings:
// UTF-16 units throughout, whatever width the engine stores a string in.

function units(text) {
    const out = [];
    for (let i = 0; i < text.length; i++) out.push(text.charCodeAt(i).toString(16));
    return out.join(".");
}

function show(parts) {
    const out = [];
    for (let i = 0; i < parts.length; i++) out.push(units(parts[i]));
    return parts.length + "[" + out.join("|") + "]";
}

const astral = "a\u{1f600}b\u{1f600}c";
const high = "\ud83d";
const low = "\ude00";

const splits = [
    () => "alpha beta  gamma ".split(" "),
    () => "alpha".split(" "),
    () => "".split(" "),
    () => " ".split(" "),
    () => "aaa".split("aa"),
    () => "aaaa".split("aa"),
    () => "abcabcabc".split("bc"),
    () => "abc".split("abcd"),
    () => "abc".split("abc"),
    () => "a,b,c,d".split(",", 0),
    () => "a,b,c,d".split(",", 1),
    () => "a,b,c,d".split(",", 2),
    () => "a,b,c,d".split(",", 4),
    () => "a,b,c,d".split(",", 5),
    () => "a,b,c,d".split(",", -1),
    () => "a,b,c,d".split(",", 2.9),
    () => "a,b,c,d".split(",", 4294967298),
    () => "a,b,c,d".split(",", "3"),
    () => "a,b,c,d".split(",", undefined),
    () => "a,b,c,d".split(",", null),
    () => "a,b,c,d".split(),
    () => "a,b,c,d".split(undefined, 0),
    () => "abc".split(""),
    () => "abc".split("", 2),
    () => "a1b1c".split(1),
    () => "anullbnull".split(null),
    () => "a-b-c".split({ toString() { return "-"; } }),
    () => "a-b-c".split({ [Symbol.split](text, limit) { return [text.length + ":" + limit]; } }, 7),
    () => "caf\u00e9 au lait".split("\u00e9"),
    () => "caf\u00e9 au lait".split("\u0142"),
    () => "\u0142\u00f3d\u017a i \u0142\u00f3d\u017a".split(" "),
    () => "\u0142\u00f3d\u017a i \u0142\u00f3d\u017a".split("\u00f3d"),
    () => "\u0142\u00f3d\u017a i \u0142\u00f3d\u017a".split("\u017a", 1),
    () => ("x" + high + "y" + high + "z").split(high),
    () => ("x" + low + high + "y").split(low + high),
    () => astral.split("b"),
    () => astral.split("\u{1f600}"),
    () => astral.split(high),
    () => astral.split(low, 1),
    () => astral.split(""),
    () => "abc".split("\u{1f600}"),
    () => "\u00e9\u00e9".split("\u00e9"),
];

const hole = ["a", , "c"];
const mixed = ["a", undefined, null, 1, 2.5, true, ["x", "y"], { toString() { return "obj"; } }];
const shrinking = ["a", "b", "c", "d"];
const growing = ["a", "b"];

const joins = [
    () => ["alpha", "Beta", "gamma"].join(" "),
    () => ["alpha", "Beta", "gamma"].join(),
    () => ["alpha", "Beta", "gamma"].join(undefined),
    () => ["alpha", "Beta", "gamma"].join(null),
    () => ["alpha", "Beta", "gamma"].join(""),
    () => ["a", "b", "c", "d"].join(""),
    () => ["a", "\u00e9", "c"].join(""),
    () => ["a", "\u0142", "c"].join(""),
    () => [].join("-"),
    () => ["only"].join("-"),
    () => ["", "", ""].join(""),
    () => ["", "", ""].join("-"),
    () => hole.join("-"),
    () => mixed.join("-"),
    () => ["a", "b"].join(7),
    () => ["a", "b"].join({ toString() { return "<>"; } }),
    () => ["caf\u00e9", "\u0142\u00f3d\u017a", "x"].join("\u00e9"),
    () => [high, low].join(""),
    () => [high, "", low].join(""),
    () => [high, low].join("-"),
    () => ["a" + high, low + "b"].join(""),
    () => ["a", "b"].join(high + low),
    () => ["a" + high, "b"].join(low),
    () => ["a", low + "b"].join(high),
    () => [low, high].join(""),
    () => [high, high, low, low].join(""),
    () => ["\u{1f600}", low].join(high),
    () => [astral, "x", astral].join("\u0142"),
    () => {
        const copy = shrinking.slice();
        return copy.join({ toString() { copy.length = 2; return "+"; } });
    },
    () => {
        const copy = growing.slice();
        return copy.join({ toString() { copy.push(3, undefined, "z"); return "+"; } });
    },
    () => {
        const copy = growing.slice();
        return copy.join({ toString() { copy[5] = "far"; return "+"; } });
    },
    () => {
        const copy = ["a", { toString() { copy[2] = "changed"; return "b"; } }, "c"];
        return copy.join("");
    },
];

for (let i = 0; i < splits.length; i++) console.log("split", i, show(splits[i]()));
for (let i = 0; i < joins.length; i++) {
    const joined = joins[i]();
    console.log("join", i, joined.length, units(joined), joined.codePointAt(0), joined.codePointAt(1));
}

// The same calls hot, so every tier runs them; their results must not drift.
let digest = 0;
for (let round = 0; round < 400; round++) {
    for (let i = 0; i < splits.length; i++) {
        const parts = splits[i]();
        digest = (digest * 31 + parts.length) | 0;
        for (let j = 0; j < parts.length; j++) digest = (digest * 31 + parts[j].length) | 0;
    }
    for (let i = 0; i < joins.length; i++) {
        const joined = joins[i]();
        digest = (digest * 31 + joined.length + (joined.codePointAt(0) | 0)) | 0;
    }
}
console.log(digest);

// A loop the tracer records: split pieces used as values, a limit, and a join of them.
const words = [];
for (let i = 0; i < 40; i++) words.push("alpha", "Beta", "\u00e9t\u00e9", "DELTA");
let total = 0;
for (let k = 0; k < 3000; k++) {
    const line = words.join(" ");
    const parts = line.split(" ");
    const some = line.split("a", 3 + (k & 3));
    total += parts.length + parts[k % parts.length].length + some.length + some[some.length - 1].length;
    if (k === 2500) words[7] = "\u0142\u00f3d\u017a";
    if (k === 2800) words[9] = high;
    if (k === 2900) words[10] = low + "tail";
    total += parts.join("").length + line.toUpperCase().split("A").length + line.toLowerCase().length;
}
console.log(total);
