// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=off --baseline=always %s
// STDOUT-FILE: jit_shape_js_template_parts.js.out

// Template literals, `String(x)` and `padStart`/`padEnd` over every kind of part, in cold
// code and in loops hot enough to be compiled. The expected output is node's.
const out = [];
// `terse` leaves out an error's message: x2 words the symbol conversion error differently.
const show = (label, f, terse) => {
    let r;
    try { r = f(); r = typeof r === "string" ? JSON.stringify(r) : `${typeof r}:${String(r)}`; }
    catch (e) { r = terse ? `throws ${e.constructor.name}` : `throws ${e.constructor.name}: ${e.message}`; }
    out.push(`${label} => ${r}`);
};
const vals = {
    negzero: -0, nan: NaN, inf: Infinity, ninf: -Infinity, e21: 1e21, em7: 1e-7, f15: 1.5, big53: 2 ** 53 + 2,
    i47: 2 ** 46, i47b: 2 ** 47, i48: -(2 ** 47) - 1, max: Number.MAX_SAFE_INTEGER, min: Number.MIN_SAFE_INTEGER,
    i31: 2147483648, n1: -1, zero: 0, nine: 9, ten: 10, k1023: 1023, k1024: 1024, neg1024: -1024,
    bigint: 123456789012345678901234567890n, nbig: -5n, t: true, f: false, nul: null, und: undefined,
    str: "s", empty: "", arr: [1, [2, 3]], obj: {}, fn: function f() {}, date0: new Date(0).getTime(),
};
for (const [k, v] of Object.entries(vals)) {
    show(`tpl1 ${k}`, () => `${v}`);
    show(`tpl2 ${k}`, () => `<${v}>`);
    show(`tpl3 ${k}`, () => `${v}${v}`);
    show(`String ${k}`, () => String(v));
    show(`new String ${k}`, () => { const s = new String(v); return typeof s + ":" + s.length + ":" + s; });
    show(`pad ${k}`, () => String(v).padStart(8) + "|" + String(v).padEnd(8, "ab") + "|");
}
const sym = Symbol("desc");
show("tpl sym", () => `${sym}`, true);
show("tpl2 sym", () => `a${sym}b`, true);
show("String sym", () => String(sym));
show("new String sym", () => new String(sym), true);
show("String()", () => String());
show("String() len", () => String().length);
show("new String()", () => typeof new String() + new String().length);
show("String(undefined)", () => String(undefined));
show("String(a,b)", () => String(1, 2));
// order and count of conversion calls
const log = [];
const mk = (name, spec) => {
    const o = {};
    if (spec.ts !== undefined) o.toString = () => { log.push(name + ".toString"); if (spec.ts === "throw") throw new RangeError(name + " ts"); return spec.ts; };
    if (spec.vo !== undefined) o.valueOf = () => { log.push(name + ".valueOf"); if (spec.vo === "throw") throw new RangeError(name + " vo"); return spec.vo; };
    if (spec.tp !== undefined) o[Symbol.toPrimitive] = (hint) => { log.push(name + ".toPrimitive(" + hint + ")"); if (spec.tp === "throw") throw new RangeError(name + " tp"); return spec.tp; };
    return o;
};
const withLog = (label, f, terse) => { log.length = 0; show(label, f, terse); out.push("   calls: " + log.join(",")); };
const a = mk("a", { ts: "A", vo: 1 }), b = mk("b", { vo: 2 }), c = mk("c", { tp: "C", ts: "x", vo: 3 });
const d = mk("d", { ts: {}, vo: 4 }), e = mk("e", { ts: {}, vo: {} }), f = mk("f", { ts: "throw" }), g = mk("g", { tp: {} });
const h = mk("h", { ts: 42 }), s2 = mk("s2", { ts: sym });
const ev = (name, v) => { log.push("eval " + name); return v; };
withLog("order tpl", () => `${ev("a", a)}-${ev("b", b)}-${ev("c", c)}-${ev("d", d)}`);
withLog("order tpl throw", () => `${ev("a", a)}-${ev("f", f)}-${ev("c", c)}`);
withLog("tpl e", () => `${e}!`);
withLog("tpl g", () => `${g}!`);
withLog("tpl h", () => `${h}${h}`);
withLog("tpl s2", () => `${s2}!`, true);
withLog("String a", () => String(a));
withLog("String b", () => String(b));
withLog("String c", () => String(c));
withLog("String d", () => String(d));
withLog("String e", () => String(e));
withLog("String f", () => String(f));
withLog("String s2", () => String(s2), true);
withLog("new String a", () => "" + new String(a).length);
withLog("concat a", () => a + "" + b);
withLog("pad obj", () => "x".padStart(mk("n", { vo: 5, ts: "9" }), mk("p", { ts: "ab", vo: 7 })));
withLog("pad obj no need", () => "xxxxxx".padStart(mk("n", { vo: 5, ts: "9" }), mk("p", { ts: "ab", vo: 7 })));
withLog("pad this", () => String.prototype.padStart.call(mk("t", { ts: "T", vo: 1 }), 3, "-"));
show("pad null this", () => String.prototype.padStart.call(null, 3));
show("pad undefined this", () => String.prototype.padEnd.call(undefined, 3));
show("pad number this", () => String.prototype.padStart.call(42, 5, 0));
// padStart cases
const subj = ["abc", "", "é", "日本", "a😀", "\ud83d", "\ude00x", "x\ud83d"];
const pads = [undefined, "", "0", "ab", "abcdefghijkl", "é", "日", "😀", "\ud83d", "\ude00", "😀x", 12];
const lens = [-1, 0, 4, 5, 8, 8.9, NaN, "7", undefined, 1e-7];
for (const s of subj) for (const p of pads) for (const n of lens) {
    const r1 = s.padStart(n, p), r2 = s.padEnd(n, p);
    out.push(`pad ${JSON.stringify(s)} ${String(n)} ${JSON.stringify(p)} => ${JSON.stringify(r1)} ${r1.length} | ${JSON.stringify(r2)} ${r2.length}`);
}
for (const n of [2 ** 29, 2 ** 29 + 1, 2 ** 30, 2 ** 31, 2 ** 32, 2 ** 53, Infinity, 1e21]) {
    show(`pad huge ${n}`, () => "abc".padStart(n).length);
    show(`pad huge fill ${n}`, () => "abc".padEnd(n, "xy").length);
    show(`pad huge empty fill ${n}`, () => "abc".padStart(n, "").length);
    show(`pad huge wide ${n}`, () => "日本".padStart(n, "é").length);
}
show("pad -inf", () => "abc".padStart(-Infinity, "x"));
// surrogate joins in templates
const hi = "\ud83d", lo = "\ude00";
show("tpl join", () => { const s = `${hi}${lo}`; return s.length + ":" + s.codePointAt(0) + ":" + (s === "😀"); });
show("tpl join3", () => { const s = `a${hi}${""}${lo}b`; return s.length + ":" + s.codePointAt(1); });
show("tpl nojoin", () => { const s = `${lo}${hi}`; return s.length + ":" + s.charCodeAt(0) + ":" + s.charCodeAt(1); });
show("tpl int between", () => { const s = `${hi}${1}${lo}`; return s.length; });
show("tpl wide", () => `日本${12}語${-3.5}😀${null}`);
show("tpl wide len", () => `日本${12}語${-3.5}😀${null}`.length);
show("tpl latin1", () => `é${255}ÿ${"x"}`);
show("tpl many", () => `${1}${2}${3}${4}${5}${6}${7}${8}${9}${10}${11}${12}${13}${14}${15}${16}${17}${18}${19}${20}`);
show("tpl empty parts", () => `${""}${""}${""}`);
show("tpl one nonempty", () => { const s = "only"; const r = `${""}${s}${""}`; return r + (r === s); });
show("tpl ints", () => { let r = ""; for (const n of [0, -0, 5, 9, 10, 99, 100, 1023, 1024, -1, -10, -1024, 123456789, -123456789, 2 ** 31, -(2 ** 31), 2 ** 46, 2 ** 47 - 1, 2 ** 47, -(2 ** 47), 2 ** 53, -(2 ** 53), 2 ** 53 + 2, 1e21, 1e-7, 0.1 + 0.2]) r += `[${n}:${n}]`; return r; });
// tagged templates and String.raw
const tag = (strings, ...values) => strings.raw.join("|") + "#" + values.map((v) => typeof v).join(",");
show("tagged", () => tag`a${1}b${"s"}c${sym}d\n`);
show("raw", () => String.raw`a${1}\n${2n}b${null}`);
show("raw call", () => String.raw({ raw: ["x", "y", "z"] }, 1, 2, 3));
// shadowed, reassigned and patched String
show("shadowed String", () => { const String = (v) => "shadow:" + v; return String(5).padStart(12, "*"); });
show("param String", () => ((String) => String(7))((v) => v * 2));
{
    const savedPad = String.prototype.padStart;
    String.prototype.padStart = function (n) { return "patched" + n + this; };
    show("patched padStart", () => String(5).padStart(8));
    show("patched padStart loop", () => { let r = ""; for (let i = 0; i < 3; i++) r += String(i * 2).padStart(8); return r; });
    String.prototype.padStart = savedPad;
    show("restored padStart", () => String(5).padStart(8));
}
{
    const g = globalThis, saved = g.String;
    const run = (i) => `${i}:${String(i * 2).padStart(8)}|${i & 1 ? "x" : "y"}`;
    let r = "";
    for (let i = 0; i < 300; i++) { if (i === 250) g.String = (v) => "<" + v + ">"; if (i > 245 && i < 255) r += run(i) + ";"; else run(i); }
    g.String = saved;
    r += run(7);
    show("reassigned global String in hot loop", () => r);
    const savedTs = Number.prototype.toString;
    Number.prototype.toString = function () { return "NUM"; };
    show("Number.prototype.toString patched", () => `${5}|${String(6)}|${5.5}|${new Number(7)}`);
    Number.prototype.toString = savedTs;
    class MyStr extends String { constructor(v) { super(v); this.extra = 1; } }
    show("subclass", () => { const m = new MyStr(42); return `${m}|${m.length}|${m instanceof String}|${typeof m}|${m.padStart(5, "0")}|${String(m)}`; });
    show("String.call", () => String.call(null, 12) + Reflect.apply(String, undefined, [13]) + [1, 2, 3].map(String).join(""));
    show("String.length/name", () => String.length + String.name + typeof String.prototype.padStart + String.prototype.padStart.length + String.prototype.padStart.name);
    show("String as callback", () => [1.5, -0, null, undefined, 2n, true, "s"].map((v) => String(v)).join());
}
// the benchmark shape, hot
{
    let t = 0, last = "";
    for (let i = 0; i < 20000; i++) { const s = `${i}:${String(i * 2).padStart(8)}|${i & 1 ? "x" : "y"}`; t += s.length; last = s; }
    out.push(`hot ${t} ${last}`);
    let u = "";
    const mixed = [1, -2, 3.5, "s", null, undefined, true, 2n, 2 ** 47, -0, NaN, "é", "日", "😀", "\ud83d", "\ude00", [1, 2], {}];
    for (let round = 0; round < 3000; round++) for (let j = 0; j < mixed.length; j++) { const v = mixed[j]; const s = `${v}:${String(v).padStart(4)}|${j}${v}`; if (round === 2999) u += s + s.length + ";"; }
    out.push(`hot mixed ${JSON.stringify(u)}`);
}

// one unit past V8's longest string (2**29 - 24): no string is built
for (const f of [undefined, "xy", "é", "日", ""]) {
    show(`pad limit ${JSON.stringify(f)}`, () => "abc".padStart(536870889, f).length + "/" + "abc".padEnd(536870889, f).length);
}
show("padEnd null this", () => String.prototype.padEnd.call(null, 3));
show("padStart undefined this", () => String.prototype.padStart.call(undefined, 3, "x"));
// String() through a hot call site, argument kinds changing under it
{
    const kinds = [5, -5, 0, -0, 1.5, 1e21, 1e-7, NaN, 2 ** 47, 2 ** 53 + 2, 12n, true, null, undefined, "s", "", "日", "😀", "\ud83d", [1, 2], {}, sym, a, c, new String("w"), new Number(3)];
    let r = "";
    for (let round = 0; round < 600; round++) for (let k = 0; k < kinds.length; k++) {
        let s;
        try { s = String(kinds[k]); } catch (e) { s = "throws " + e.message; }
        if (round === 599) r += `${typeof s}:${s}|`;
    }
    out.push("hot String kinds " + JSON.stringify(r));
    let z = 0, zs = "";
    for (let i = 0; i < 3000; i++) { const s = String(); z += s.length; const u = String(i, 9); zs = u; }
    out.push(`hot String() ${z} ${zs}`);
    let o = "";
    for (let i = 0; i < 3000; i++) { log.length = 0; const s = String(i % 2 ? a : c); if (i > 2997) o += s + ":" + log.join(",") + ";"; }
    out.push("hot String objects " + o);
    let th = "";
    for (let i = 0; i < 3000; i++) { try { String(i === 2999 ? f : i); } catch (e) { th = e.constructor.name + ":" + e.message; } }
    out.push("hot String throw " + th);
}
// templates of 2..9 parts over every string width, hot, built and measured
{
    const texts = ["a", "é", "日", "😀", "\ud83d", "\ude00", "", "x\ud83d", "\ude00y", "ascii text", "ÿþ"];
    const nums = [0, 7, -7, 1023, 1024, 123456, -123456, 2 ** 31, -(2 ** 31), 2 ** 46, 2 ** 47, 1.5, -0, NaN, Infinity, 1e21, 1e-7, 0.1 + 0.2];
    const K = 700;
    const build = (p, q, n, w) => {
        let t = 0, last = "";
        for (let i = 0; i < K; i++) {
            const s2 = `${p}${q}`;
            const s3 = `${p}-${q}`;
            const s4 = `${p}${n}${q}!`;
            const s5 = `${n}:${String(n).padStart(w)}|${i & 1 ? p : q}`;
            const s6 = `${p}${q}${p}${q}${p}${q}`;
            const s7 = `<${p}|${n}|${q}>`;
            const s8 = `${p}${n}${q}${n}${p}${n}${q}${n}`;
            const s9 = `${p}${q}${p}${q}${p}${q}${p}${q}${p}`;
            t += s2.length + s3.length + s4.length + s5.length + s6.length + s7.length + s8.length + s9.length;
            if (i === K - 1) last = [s2, s3, s4, s5, s6, s7, s8, s9].join("\u0001");
        }
        return t + ":" + JSON.stringify(last);
    };
    const measure = (p, q, n, w) => {
        let t = 0;
        for (let i = 0; i < K; i++) {
            t += `${n}:${String(n).padStart(w)}|${i & 1 ? p : q}`.length;
            t += `${p}${n}${String(q).padEnd(w, "*")}${p}`.length;
            t += `${String(n).padStart(w, "日")}${q}${String(p).padStart(w, "é")}${n}`.length;
            t += `${p}${q}${n}${i}${-i}`.length;
        }
        return t;
    };
    for (let x = 0; x < texts.length; x++) {
        const p = texts[x], q = texts[(x * 7 + 3) % texts.length], n = nums[x % nums.length], m = nums[(x * 5 + 2) % nums.length];
        out.push(`build ${x} ${build(p, q, n, 8)}`);
        out.push(`build' ${x} ${build(q, p, m, 3)}`);
        out.push(`measure ${x} ${measure(p, q, n, 8)} ${measure(q, p, m, 12)} ${measure(p, p, i => i, 2)}`);
    }
    for (let y = 0; y < nums.length; y++) {
        out.push(`nums ${y} ${build("a", "é", nums[y], 10)} ${measure("😀", "\ud83d", nums[y], 9)} ${measure("\ud83d", "\ude00", nums[y], 0)}`);
    }
    // one loop, part kinds changing under a compiled trace
    const mixed = [1, "a", -2, "é", 3.5, "日", null, "😀", undefined, "\ud83d", true, "\ude00", 2 ** 47, "", 12n, [1], {}];
    let t = 0, tail = "";
    for (let i = 0; i < 20000; i++) {
        const v = mixed[i % mixed.length], u = mixed[(i * 5 + 1) % mixed.length];
        const s = `${v}${u}:${String(v).padStart(6)}|${String(u).padEnd(5, "é")}${i}`;
        t += s.length + `${u}${v}${i & 7}`.length;
        if (i > 19982) tail += s + "\u0001";
    }
    out.push(`mixed trace ${t} ${JSON.stringify(tail)}`);
    // int digit counts
    let d = "", dl = 0;
    for (let e = 0; e < 16; e++) for (const sign of [1, -1]) {
        const base = sign * 10 ** e;
        for (let i = 0; i < 400; i++) { const v = base + (i & 1) - 1; const s = `${v}|${v + 1}`; dl += s.length; if (i > 397) d += s + ","; }
    }
    out.push(`digits ${dl} ${d}`);
}
console.log(out.join("\n"));
