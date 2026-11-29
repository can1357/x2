// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT-FILE: number_formatting.out

const out = [];
// A requested precision uses ties toward larger magnitude, including decimal
// scales below zero; shortest notation and signed zero have different rules.
for (const [actual, want] of [
    [(125).toPrecision(2), "1.3e+2"], [(-125).toExponential(1), "-1.3e+2"],
    [(2 ** -20).toFixed(19), "0.0000009536743164063"],
    [(-0).toFixed(100), "0." + "0".repeat(100)],
    [(Number.MIN_VALUE).toPrecision(2), "4.9e-324"],
    [(12300).toExponential(), "1.23e+4"], [(0.0000123).toExponential(), "1.23e-5"],
]) if (actual !== want) throw Error(actual + " vs " + want);
for (const x of [666500333.3333335, 0.5, 2.5, -2.5, 1.005, 1.45, 8.345, -0.0001, 1e21, 123.456, 0.000001234, 5e-324, 1.7976931348623157e308, -0, 25, 999.9999]) {
    out.push(x.toFixed(2), x.toExponential(3), x.toPrecision(4));
}
for (const x of [0.1, -255.5, 1 / 3, 2 ** 60 + 2 ** 10]) out.push(x.toString(2), x.toString(7), x.toString(16));
for (const x of [666500333.3333335, 1.005, 1.45, -0.0001, 1e21, 123.456, 0.000001234, -0]) out.push(x.toString(36));
out.push((666500333.3333335).toFixed(6), (0.5).toFixed(0), (1.5).toFixed(0), (2.5).toExponential(0),
    (25).toExponential(0), (123.456).toExponential(), (0.00001).toPrecision(1), (1e-7).toPrecision(2),
    (123456).toPrecision(2), (NaN).toFixed(2), (Infinity).toExponential(200), (-Infinity).toPrecision(200),
    (1e20).toFixed(2), (0).toExponential(2), (-0).toFixed(1));
for (const [f, a] of [["toFixed", 101], ["toExponential", -1], ["toPrecision", 0], ["toString", 37], ["toFixed", Infinity]]) {
    try { (1)[f](a); out.push("no"); } catch (e) { out.push(e instanceof RangeError ? e.message : "wrong"); }
}
console.log(JSON.stringify(out));
