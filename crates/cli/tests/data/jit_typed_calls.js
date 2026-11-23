// The `_x2.sig_*` natives (ADR 0184) called from JS code on JS numbers: ints, -0, NaN,
// integral floats beyond the immediate range, u32 above 2^31, f32 rounding. Every tier
// prints the same.
import * as x2 from "py:_x2";

function fmt(x) {
    return Object.is(x, -0) ? "-0" : String(x);
}

const values = [
    0, -0, 1, -1, 127, 128, -128, -129, 255, 256, 32767, -32768, 65535, 65536,
    2147483647, -2147483648, 2147483648, 4294967295, 4294967296, 2 ** 46 - 1, -(2 ** 46),
    2 ** 46, 2 ** 53, -(2 ** 62), 2 ** 63, 2 ** 64, 0.5, -1.5, NaN, Infinity, -Infinity, 0.1,
    16777217, 3.4028235677973366e38, 1e39, true, false, null, undefined, "7",
];

// `f` is the native itself (a plain call of a local). The values it takes are found first
// (that loop raises, so it stays interpreted); the hot loop then calls it on those alone, so
// it is compiled.
function sweep(name, f) {
    const ok = [];
    const thrown = [];
    for (let k = 0; k < values.length; k++) {
        try {
            f(values[k]);
            ok.push(values[k]);
        } catch (e) {
            thrown.push(k);
        }
    }
    const out = [];
    for (let round = 0; round < 40; round++) {
        for (let k = 0; k < ok.length; k++) {
            const r = fmt(f(ok[k]));
            if (round === 39) out.push(r);
        }
    }
    console.log(name, out.join(" "), "| throws", thrown.join(" "));
}

sweep("sig_i8", x2.sig_i8);
sweep("sig_i16", x2.sig_i16);
sweep("sig_i32", x2.sig_i32);
sweep("sig_u8", x2.sig_u8);
sweep("sig_u16", x2.sig_u16);
sweep("sig_u32", x2.sig_u32);
sweep("sig_scale", x2.sig_scale);
sweep("sig_bool", x2.sig_bool);
sweep("sig_unot", x2.sig_unot);
sweep("sig_ptr", x2.sig_ptr);
sweep("sig_not", x2.sig_not);
sweep("sig_f32", x2.sig_f32);
sweep("sig_f32_in", x2.sig_f32_in);
sweep("sig_checked", x2.sig_checked);

// One loop calling natives of several kinds on values every typed entry takes.
const { sig_i8, sig_u32, sig_f32, sig_f32_in, sig_not, sig_ptr, sig_unot, sig_scale } = x2;
function kinds(n) {
    let t = 0;
    let flags = 0;
    for (let i = 0; i < n; i++) {
        t += sig_i8(i * 37) + sig_u32(-i) + sig_f32(i * 0.1) + sig_f32_in(i + 0.5);
        t += sig_ptr(i) + sig_unot(i) + sig_scale(i - 500);
        if (sig_not(i < 700)) flags++;
    }
    return `${fmt(t)} ${flags}`;
}
console.log("kinds", kinds(1000));

function mix(n) {
    let t = 0;
    for (let i = 0; i < n; i++) {
        t += x2.sig_mix((i % 256) - 128, i % 256, -i, i, i * 1000 - 2 ** 31, 2 ** 32 - 1 - i,
            i * 0.1, i / 3);
    }
    return t;
}
console.log("mix", fmt(mix(5000)));

function counter(n) {
    const base = x2.sig_count();
    let t = 0;
    for (let i = 0; i < n; i++) {
        x2.sig_bump(i);
        t += x2.sig_count() - base;
    }
    return t;
}
console.log("counter", counter(5000), counter(3));

console.log("check", x2.sig_i32(2147483648), x2.sig_u32(-1), x2.sig_f32(0.1), x2.sig_unot(0));
