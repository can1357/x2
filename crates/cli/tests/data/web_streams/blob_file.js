// RUN: %tiers %s
// STDOUT-FILE: blob_file.out

// `node:buffer` exposes Blob before its default stream is needed. Creating the
// host stream must not consult user-replaced Object or Symbol methods.
import { Blob as BufferBlob } from "node:buffer";
{
    const bytes = new BufferBlob(["x"]);
    const define = Object.defineProperty, own = Object.getOwnPropertyDescriptor, key = Symbol.for;
    let stream;
    try {
        Object.defineProperty = Object.getOwnPropertyDescriptor = Symbol.for = () => { throw Error("guest hook during stream initialization"); };
        stream = bytes.stream();
    } finally {
        Object.defineProperty = define;
        Object.getOwnPropertyDescriptor = own;
        Symbol.for = key;
    }
    if ((await stream.getReader().read()).value[0] !== 120) throw Error("lost blob byte");
}
const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }
const desc = (b) => `size=${b.size} type=${JSON.stringify(b.type)} name=${JSON.stringify(b.name)} blob=${b instanceof Blob}`;
const b = new Blob(["abc", new Uint8Array([100, 101]), new Uint16Array([0x6766]).buffer, new Blob(["h"])], { type: "Text/Plain" });
log(desc(b), await b.text(), b.lastModified);
for (const ty of ["text/plain", "TEXT/HTML", "application/json", "text/html", "application/javascript", "application/x-www-form-urlencoded", "a\u00e9", "", undefined, 5, "image/png;q=1"]) log(JSON.stringify(ty), JSON.stringify(new Blob([], { type: ty }).type));
const s = b.slice(1, 5); log(desc(s), await s.text());
log(await b.slice(-3).text(), await b.slice(2, 1).text(), b.slice(undefined, undefined, "X/Y").type, b.slice(0, 1, "text/plain").type, JSON.stringify(b.slice(0, 1, 5).type), b.slice(1.7, 2.9).size, b.slice("1").size, b.slice(NaN, Infinity).size);
log(await s.slice(1, 3).text(), s.slice(1, 3).size);
log(show(await b.bytes()), (await b.arrayBuffer()).byteLength, JSON.stringify(await new Blob(['{"a":[1]}']).json()));
await t("non-array", () => new Blob("abc"));
await t("set", () => new Blob(new Set(["x"])));
log(await new Blob([1, {}, null, undefined, true]).text(), new Blob().size, new Blob(null).size, new Blob(undefined).size);
log(show(await new Blob(["\ud800"]).bytes()), await new Blob([new Uint8Array([0xef, 0xbb, 0xbf, 0x41])]).text());
const st = b.stream(); log(st instanceof ReadableStream, await collect(st));
const st2 = new Blob(["abcdefgh"]).stream(3); const r2 = st2.getReader(); log(res(await r2.read()), res(await r2.read()));
log(await new Blob([]).stream().text(), "|", await new Blob(["xyz"]).stream().text());
await t("blob byob", () => new Blob(["byob!"]).stream().getReader({ mode: "byob" }));
await t("exists", () => b.exists()); log("stat", b.stat());
for (const m of ["write", "writer", "unlink", "delete"]) await t(m, () => b[m]());
const named = new Blob(["n"]); named.name = 5; log(JSON.stringify(named.name)); named.name = "nm"; log(named.name);
const f = new File(["abc"], "a.txt", { type: "text/plain", lastModified: 42 });
log(desc(f), f.lastModified, Object.getPrototypeOf(f) === Blob.prototype, File.prototype === Blob.prototype, f instanceof Blob);
log(desc(f.slice(1)), f.slice(1).lastModified);
await t("file 1 arg", () => new File(["x"]));
log(JSON.stringify(new File([], undefined).name), JSON.stringify(new File([], null).name), JSON.stringify(new File([], 12).name), JSON.stringify(new File([], { toString() { return "ts"; } }).name));
for (const lm of ["12", 1.7, -1, NaN, undefined]) log("lm", lm, new File([], "x", { lastModified: lm }).lastModified === (lm === undefined ? undefined : lm) || typeof new File([], "x", { lastModified: lm }).lastModified);
log(Math.abs(Date.now() - new File([], "now").lastModified) < 1000);
log(await new File([f, "d"], "c").text(), JSON.stringify(f), Object.keys(f).length);
log(await (await new Response(b).blob()).text());
const fd = new Blob(["a=1&b=%20x"], { type: "application/x-www-form-urlencoded" });
log(JSON.stringify([...(await fd.formData())]));
await t("formData none", () => new Blob(["x"]).formData());
await t("formData multipart no boundary", () => new Blob(["x"], { type: "multipart/form-data" }).formData());
await t("formData multipart bad", () => new Blob(["x"], { type: "multipart/form-data; boundary=abc" }).formData());
for (const t of ["image/png", "text/plain", "Text/Plain", "application/x-foo", "video/mp4", "text/x-foo", "application/vnd.lotus-1-2-3"]) { const b = new Blob(["ab"], {type: t}); console.log(t, JSON.stringify(b.slice(1).type), JSON.stringify(b.slice(0,0).type)); }
{ const f = new File(["ab"], "n.txt"); console.log(JSON.stringify(f.slice(0, 0).name), JSON.stringify(new Blob(["abc"]).slice("text/zz").type), new Blob(["abc"]).slice(1, "Q/R").type, new Blob(["abc"]).slice(1, "Q/R").size); }
