// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_template_args.js.out

// Template literals whose number parts arrive boxed (arguments, array items) and whose other
// parts are often `""` (`${x ?? ""}`), in functions hot enough to be compiled; the same site
// then meets floats, negative and large ints, strings and objects. The expected output is node's.
function size(width, height) { return `${width}x${height ?? ""}`; }
function wrap(a, b) { return `${""}[${a}${""}${b}]${""}`; }
function only(a) { return `${a}${""}`; }

const widths = [80, 80, 81, -1, 0, 7, 2 ** 40, -(2 ** 46), 120];
const heights = [undefined, undefined, "", 24, null, "tall", 0];
const seen = new Map();
for (let round = 0; round < 40; round++) {
    for (const w of widths) {
        for (const h of heights) {
            const key = size(w, h);
            seen.set(key, (seen.get(key) ?? 0) + 1);
        }
    }
}
console.log([...seen].map(([k, n]) => `${k}=${n}`).join(" "));

const late = [];
for (let round = 0; round < 30; round++) {
    late.push(size(round, undefined), wrap(round, round % 3 ? "" : round));
}
// The same sites after compilation, with parts of other kinds.
late.push(size(-0, undefined), size(1.5, ""), size(NaN, 2), size("w", "h"), size({ toString: () => "obj" }, 1));
late.push(wrap(-0, 0.25), wrap("", ""), wrap(1e21, undefined), only(42), only(""), only(-0));
console.log(late.join(","));
