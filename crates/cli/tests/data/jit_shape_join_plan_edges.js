// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_shape_join_plan_edges.out

// The join plan of a trace (an unchanged array's join, and the case conversions and split
// lengths of its result, taken from the recording) must give way whenever the array, its
// items, the separator or a builtin changes under the loop.

const high = "\ud83d";
const low = "\ude00";

function fresh() {
    const words = [];
    for (let i = 0; i < 5; i++) words.push("alpha", "Beta", "gamma", "DELTA");
    return words;
}

// One number per iteration from everything the loop body can observe of the join.
function mix(t, line, k) {
    const upper = line.toUpperCase();
    const lower = line.toLowerCase();
    t = (t * 31 + line.length + (line.charCodeAt(k % (line.length || 1)) | 0)) | 0;
    t = (t * 31 + upper.split(" ").length + line.split("a").length + lower.split("").length) | 0;
    t = (t * 31 + (upper.charCodeAt(k % (upper.length || 1)) | 0) + (lower.charCodeAt(k % (lower.length || 1)) | 0)) | 0;
    return (t * 31 + line.split("mm").length + line.split().length + upper.length) | 0;
}

// `change(words, k)` runs before each join of the same array object.
function run(change) {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        change(words, k);
        const line = words.join(" ");
        t = mix(t, line, k);
    }
    return t;
}

function inline(name, body) {
    console.log(name, body());
}

// The loops below repeat `run` by hand: the array must be a local of the looping frame for
// the plan to apply, and the mutation must happen in that same frame.
inline("stable", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) t = mix(t, words.join(" "), k);
    return t;
});

inline("equal content, other object", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 600) words[3] = ["DEL", "TA"].join("");
        if (k === 601) words[7] = "DEL" + "ta".toUpperCase();
        t = mix(t, words.join(" "), k);
    }
    return t + words.join("|").length;
});

inline("item replaced", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k % 250 === 249) words[k % words.length] = "x" + k;
        t = mix(t, words.join(" "), k);
    }
    return t;
});

inline("length set", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 500) words.length = 7;
        if (k === 650) words.length = 9;
        if (k === 800) words.length = 0;
        if (k === 850) words.length = 1;
        t = mix(t, words.join(" "), k);
    }
    return t;
});

inline("push and pop", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 500) words.push("omega");
        if (k === 700) words.pop();
        if (k === 750) words.shift();
        t = mix(t, words.join(" "), k);
    }
    return t;
});

inline("hole", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 600) delete words[4];
        if (k === 750) words[30] = "far";
        t = mix(t, words.join(" "), k);
    }
    return t;
});

inline("non-string items", () => {
    const words = fresh();
    let t = 0;
    let calls = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 500) words[2] = 17;
        if (k === 600) words[3] = undefined;
        if (k === 650) words[5] = null;
        if (k === 700) words[6] = { toString() { calls++; return "obj" + calls; } };
        if (k === 800) words[8] = ["n", "e", "s", "t"];
        t = mix(t, words.join(" "), k);
    }
    return t + calls;
});

inline("item mutates the array", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) words[1] = { toString() { words[2] = "late" + words.length; return "now"; } };
        t = mix(t, words.join(" "), k);
    }
    return t;
});

inline("separator variable", () => {
    const words = fresh();
    let t = 0;
    let sep = " ";
    for (let k = 0; k < 900; k++) {
        if (k === 500) sep = "a";
        if (k === 600) sep = undefined;
        if (k === 650) sep = null;
        if (k === 700) sep = 7;
        if (k === 750) sep = { toString() { words.length = 6; return "-"; } };
        if (k === 800) sep = "";
        t = mix(t, words.join(sep), k);
    }
    return t;
});

inline("no separator", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) words[0] = "a,b";
        const line = words.join();
        t = (mix(t, line, k) + line.split(",").length) | 0;
    }
    return t;
});

inline("empty strings", () => {
    const words = ["", "", "", ""];
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) words[2] = "z";
        const line = words.join("");
        t = (mix(t, line, k) + (line === "" ? 1 : 2)) | 0;
    }
    return t;
});

inline("surrogates pair across parts", () => {
    const words = ["a" + high, low + "b", high, "", low, "\u0142", low, high];
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 600) words[3] = "x";
        if (k === 750) words[2] = "\u{1f600}" + high;
        const line = words.join("");
        const spaced = words.join(low);
        t = (mix(t, line, k) * 31 + line.codePointAt(1) + line.codePointAt(3) + spaced.length + spaced.codePointAt(2)) | 0;
        t = (t + line.split(high).length + spaced.split(low + high).length + line.split("\u{1f600}").length) | 0;
    }
    return t;
});

inline("case mappings beyond ASCII", () => {
    const words = ["stra\u00dfe", "\u039f\u0394\u039f\u03a3", "\u00ff\u00b5", "i\u0307", "\ufb01n", "ABC", "abc"];
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) words[5] = "\u03a3";
        const line = words.join(" ");
        const upper = line.toUpperCase();
        const lower = line.toLowerCase();
        t = (t * 31 + upper.length + lower.length + upper.charCodeAt(k % upper.length) + lower.charCodeAt(k % lower.length)) | 0;
        t = (t + upper.split("S").length + lower.split("\u03c2").length + upper.toUpperCase().length + lower.toLowerCase().split(" ").length) | 0;
    }
    return t;
});

inline("unchanged case", () => {
    const words = ["ALPHA", "BETA", "42", "-"];
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) words[1] = "beta";
        const line = words.join("_");
        const upper = line.toUpperCase();
        t = (t * 31 + (upper === line ? 3 : 5) + upper.split("_").length + upper.toLowerCase().split("a").length) | 0;
    }
    return t;
});

inline("the result escapes", () => {
    const words = fresh();
    const kept = [];
    let t = 0;
    for (let k = 0; k < 900; k++) {
        const line = words.join("-");
        const upper = line.toUpperCase();
        if (k % 300 === 7) kept.push(line, upper);
        if (k === 500) words[0] = "first";
        t = (t + line.length + upper.split("A").length) | 0;
    }
    return t + kept.join("/").length + kept[1].charCodeAt(0) + kept[4].split("-").length;
});

inline("own join", () => {
    const words = fresh();
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) words.join = function (sep) { return "own" + sep + this.length; };
        t = mix(t, words.join(" "), k);
    }
    return t;
});

inline("patched Array.prototype.join", () => {
    const words = fresh();
    const builtin = Array.prototype.join;
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 700) Array.prototype.join = function (sep) { return "patched" + sep + this.length; };
        if (k === 800) Array.prototype.join = builtin;
        t = mix(t, words.join(" "), k);
    }
    Array.prototype.join = builtin;
    return t;
});

inline("patched String.prototype methods", () => {
    const words = fresh();
    const { toUpperCase, toLowerCase, split } = String.prototype;
    let t = 0;
    for (let k = 0; k < 900; k++) {
        if (k === 600) String.prototype.toUpperCase = function () { return "up:" + this.length; };
        if (k === 700) String.prototype.split = function (sep) { return [this.length, sep, 1]; };
        if (k === 750) String.prototype.toLowerCase = function () { return "low"; };
        if (k === 800) {
            String.prototype.toUpperCase = toUpperCase;
            String.prototype.split = split;
            String.prototype.toLowerCase = toLowerCase;
        }
        const line = words.join(" ");
        t = (t * 31 + line.toUpperCase().split(" ").length + line.split("a").length + line.toLowerCase().length) | 0;
    }
    String.prototype.toUpperCase = toUpperCase;
    String.prototype.split = split;
    String.prototype.toLowerCase = toLowerCase;
    return t;
});

inline("separator of the split varies", () => {
    const words = fresh();
    const seps = ["a", " ", "", "mm", undefined, "\u0142", { [Symbol.split](text) { return [text.length, 2]; } }, 1];
    let t = 0;
    for (let k = 0; k < 900; k++) {
        const line = words.join("1");
        t = (t * 31 + line.split(seps[k < 600 ? 0 : k % seps.length]).length) | 0;
    }
    return t;
});

// Through a callee and with the mutation hidden in a callback, as `run` shapes it.
console.log("callee stable", run(() => {}));
console.log("callee replaced", run((words, k) => { if (k === 700) words[1] = "B" + "eta"; }));
console.log("callee resized", run((words, k) => { if (k === 700) words.length = 3; }));
