// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --baseline=on --jit-hotloop=4 --deopt-stress --gc-verify %s
// STDOUT: number strings ok

function equals(got, expected) {
    if (got !== expected) throw new Error(JSON.stringify({ got, expected }));
}

// A digit can fall at the end of one payload word, or at the start of the next;
// a dynamic string can also force the same loop off the Latin-1 path.
function renderDigits(prefix, suffix, end) {
    const output = new Array(16).fill("");
    let length = 0;
    for (let i = 0; i < end; i++) {
        output[i & 15] = `${prefix}:${i & 7}${suffix}`;
        length += `${prefix}:${i & 7}${suffix}`.length;
    }
    return [output, length];
}
for (const [prefix, suffix] of [["abcdef", "ø"], ["abcdefg", "x"], ["\ud83d", "\ude03"], ["日本", "😃"]]) {
    const [digits, length] = renderDigits(prefix, suffix, 128);
    for (let i = 0; i < digits.length; i++) equals(digits[i], prefix + ":" + (i & 7) + suffix);
    equals(length, 128 * (prefix.length + 2 + suffix.length));
}

// Cross decimal-width and int32 boundaries within the same hot join, including
// two number parts, wide text, and outputs beyond the packed join's capacity.
function renderCounters(prefix, start, step, len) {
    const rows = new Array(len);
    for (let i = 0; i < len; i++) {
        const n = start + i * step;
        rows[i] = [`${prefix}:${n}`, `${n}-${n + step}`];
    }
    return rows;
}
for (const [prefix, start, step] of [
    ["item", 3, 1], ["item", 93, 1], ["item", 2147483640, 1],
    ["item", -2147483640, -1], ["é", -97, -1], ["日本", 7, 1],
    ["x".repeat(80), 97, 1], ["value", -5.125, 0.25],
]) {
    const counters = renderCounters(prefix, start, step, 32);
    for (let i = 0; i < counters.length; i++) {
        const n = start + i * step;
        equals(counters[i][0], prefix + ":" + n.toString());
        equals(counters[i][1], n.toString() + "-" + (n + step).toString());
    }
}

function renderSeams(high, low, count) {
    const rows = new Array(count);
    for (let i = 0; i < count; i++) rows[i] = `${high}${low}:${i + 95}`;
    return rows;
}
const seams = renderSeams("\ud83d", "\ude03", 64);
for (let i = 0; i < seams.length; i++) equals(seams[i], "😃:" + (i + 95).toString());

function renderCache(cast, add) {
    for (let i = 0; i < 2048; i++) {
        cast[i & 1023] = String(i & 1023);
        add[i & 1023] = "" + (i & 1023);
    }
}
const cast = new Array(1024).fill("");
const add = new Array(1024).fill("");
renderCache(cast, add);
for (let i = 0; i < 1024; i++) {
    equals(cast[i], i.toString());
    equals(add[i], cast[i]);
}

function renderNumbers(inputs, left, right) {
    const output = new Array(inputs.length);
    for (let i = 0; i < inputs.length; i++) {
        const n = inputs[i];
        output[i] = [String(n), "" + n, n + "", left + n, n + right, `${left}${n}${right}`, n.toString()];
    }
    return output;
}

// These are Bun's decimal spellings. Runtime arithmetic also crosses signed 32-bit,
// immediate-tag, and binary64 safe integer boundaries in a hot loop.
const cases = [
    [0, "0"], [-0, "0"], [1, "1"], [7, "7"], [-8, "-8"], [9, "9"], [10, "10"],
    [999, "999"], [1023, "1023"], [1024, "1024"], [NaN, "NaN"],
    [Infinity, "Infinity"], [-Infinity, "-Infinity"], [0.1, "0.1"], [-3.25, "-3.25"],
    [1e-6, "0.000001"], [1e-7, "1e-7"], [1e20, "100000000000000000000"], [1e21, "1e+21"],
    [Number.MIN_VALUE, "5e-324"], [Number.MAX_VALUE, "1.7976931348623157e+308"],
    [2147483647, "2147483647"], [2147483648, "2147483648"], [-2147483648, "-2147483648"],
    [-2147483649, "-2147483649"], [-1 >>> 0, "4294967295"],
    [70368744177663, "70368744177663"], [70368744177664, "70368744177664"],
    [9007199254740991, "9007199254740991"], [9007199254740992, "9007199254740992"],
];
function cross(bound, steps) {
    const result = [];
    for (let i = 0; i < steps; i++) result.push(`${bound + i}`);
    return result;
}
for (let round = 0; round < 12; round++) {
    const left = round % 2 ? "aø" : "\ud83d";
    const right = round % 2 ? ":z" : "\ude03";
    const rows = renderNumbers(cases.map(([n]) => n), left, right);
    for (let i = 0; i < rows.length; i++) {
        const [, text] = cases[i];
        const wanted = [text, text, text, left + text, text + right, left + text + right, text];
        for (let j = 0; j < wanted.length; j++) equals(rows[i][j], wanted[j]);
    }
    equals(cross(2147483647, 16)[15], "2147483662");
    equals(cross(70368744177663, 16)[15], "70368744177678");
    equals(cross(9007199254740990, 16)[3], "9007199254740992");
}
console.log("number strings ok");
