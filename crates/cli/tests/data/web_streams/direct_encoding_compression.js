// RUN: %tiers %s
// STDOUT-FILE: direct_encoding_compression.out

const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }
const later = () => new Promise((r) => setTimeout(r, 1));
// Direct streams.
let pulls = 0;
const d = new ReadableStream({ type: "direct", pull(c) { pulls++; log("keys", Object.keys(c).join(","), Object.getPrototypeOf(c) === null); log("w", c.write("hello "), c.write(new Uint8Array([65, 66]))); c.flush(); c.write("x"); if (pulls === 2) c.close(); }, cancel(r) { log("dcancel", r); } });
const dr = d.getReader();
for (let i = 0; i < 3; i++) log(res(await dr.read()));
log("pulls", pulls);
await t("direct text", () => new ReadableStream({ type: "direct", async pull(c) { c.write("a"); await later(); c.write("b"); c.close(); } }).text());
await t("direct resolve w/o close", () => new ReadableStream({ type: "direct", async pull(c) { c.write("a"); await later(); c.write("b"); } }).text());
await t("direct sync later", () => new ReadableStream({ type: "direct", pull(c) { c.write("s"); setTimeout(() => { c.write("t"); c.close(); }, 1); } }).text());
await t("direct end", () => new ReadableStream({ type: "direct", pull(c) { c.write("e"); c.end(); } }).bytes().then(show));
await t("direct close(err)", () => new ReadableStream({ type: "direct", pull(c) { c.write("p"); c.close(new Error("source failed")); } }).text());
await t("direct throws", () => new ReadableStream({ type: "direct", pull() { throw new Error("thrown"); } }).text());
await t("direct rejects", () => new ReadableStream({ type: "direct", async pull(c) { c.write("x"); await later(); throw new Error("rej"); } }).text());
await t("direct close(0)", () => new ReadableStream({ type: "direct", pull(c) { c.write("z"); c.close(0); } }).text());
await t("direct late write", () => new ReadableStream({ type: "direct", pull(c) { c.write("hw"); c.close(); log("late", c.write("more")); } }).text());
await t("direct byob", () => new ReadableStream({ type: "direct", pull(c) {} }).getReader({ mode: "byob" }));
await t("direct response", () => new Response(new ReadableStream({ type: "direct", async pull(c) { c.write("resp"); await later(); c.write("onse"); c.close(); } })).text());
const dc = new ReadableStream({ type: "direct", pull(c) { c.write("1"); }, cancel(r) { log("cancelled with", r); } });
const dcr = dc.getReader(); log(res(await dcr.read())); await dcr.cancel("bye");
// Encoding streams.
const tes = new TextEncoderStream(); log(tes.encoding);
const tw = tes.writable.getWriter(); tw.write("h€"); tw.write("\ud83d"); tw.write("\ude00!"); tw.write(5); tw.write("\ud800"); tw.close();
log(await collect(tes.readable));
const tds = new TextDecoderStream("utf-8", { fatal: false }); log(tds.encoding, tds.fatal, tds.ignoreBOM);
const dw = tds.writable.getWriter(); dw.write(new Uint8Array([0xef, 0xbb, 0xbf, 0x68, 0xe2])); dw.write(new Uint8Array([0x82, 0xac])); dw.write(new Uint8Array([0xe2])); dw.close();
log(await collect(tds.readable));
await t("tds bad label", () => new TextDecoderStream("nope"));
const tds2 = new TextDecoderStream(); const dw2 = tds2.writable.getWriter(); dw2.write("str").catch(() => {}); await t("tds string", () => tds2.readable.getReader().read());
const tds3 = new TextDecoderStream("utf-16le"); const dw3 = tds3.writable.getWriter(); dw3.write(new Uint8Array([0x68, 0, 0x69])); dw3.write(new Uint8Array([0])); dw3.close(); log(await collect(tds3.readable));
const tds4 = new TextDecoderStream("utf-8", { fatal: true }); const dw4 = tds4.writable.getWriter(); dw4.write(new Uint8Array([0xff])).catch(() => {}); await t("fatal", () => tds4.readable.getReader().read());
log(await new ReadableStream({ start(c) { c.enqueue(new Uint8Array([0xc3])); c.enqueue(new Uint8Array([0xa9])); c.close(); } }).pipeThrough(new TextDecoderStream()).text());
log(await new Response("a€b").textStream().text());
// Compression.
const comp = async (fmt, chunks) => { const cs = new CompressionStream(fmt); const w = cs.writable.getWriter(); for (const c of chunks) w.write(c).catch(() => {}); w.close().catch(() => {}); return await collect(cs.readable); };
const bytesOf = async (s) => new Uint8Array(await new Response(s).arrayBuffer());
const dec = async (fmt, chunks) => { const cs = new DecompressionStream(fmt); const w = cs.writable.getWriter(); for (const c of chunks) w.write(c).catch(() => {}); w.close().catch(() => {}); return await new Response(cs.readable).text(); };
for (const f of ["gzip", "deflate", "deflate-raw", "brotli", "zstd"]) {
  log(f, await comp(f, ["hello ", new Uint8Array([119, 111, 114, 108, 100])]));
  const cs = new CompressionStream(f); const w = cs.writable.getWriter(); w.write("roundtrip " + f); w.close();
  const all = await bytesOf(cs.readable);
  await t(f + " roundtrip", () => dec(f, [all.subarray(0, 3), all.subarray(3)]));
  await t(f + " truncated", () => dec(f, [all.subarray(0, all.length - 2)]));
  await t(f + " trailing", () => dec(f, [all, new Uint8Array([1, 2, 3])]));
  await t(f + " double", () => dec(f, [all, all]));
  await t(f + " garbage", () => dec(f, [new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8])]));
  await t(f + " empty", () => dec(f, []));
  log(f + " empty comp", await comp(f, []));
}
await t("comp number", () => comp("gzip", [5]));
await t("bad format", () => new CompressionStream("br"));
await t("no format", () => new DecompressionStream());
const big = "abcdefghij".repeat(10000);
const bc = new CompressionStream("gzip"); const bw = bc.writable.getWriter(); bw.write(big); bw.close();
log("big roundtrip", (await new Response(new Response(bc.readable).body.pipeThrough(new DecompressionStream("gzip"))).text()) === big);
