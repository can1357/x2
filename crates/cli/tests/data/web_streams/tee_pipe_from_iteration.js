// RUN: %tiers %s
// STDOUT-FILE: tee_pipe_from_iteration.out

const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }
const wr = new WritableStream().getWriter(); const cl = wr.closed; const rd = wr.ready; wr.releaseLock();
await t("released closed", () => cl); await t("released ready", () => rd); await t("released closed2", () => wr.closed);
// tee / pipe / from.
const [a, b] = new ReadableStream({ start(c) { c.enqueue("x"); c.enqueue({ o: 1 }); c.close(); } }).tee();
const ra = a.getReader(); const rb = b.getReader();
const x1 = await ra.read(); const y1 = await rb.read(); log(x1.value === y1.value, res(await ra.read()), res(await ra.read()), res(await rb.read()));
let cancelReason;
const src = new ReadableStream({ cancel(r) { cancelReason = r; } });
const [c1, c2] = src.tee(); c1.cancel("one"); await c2.cancel("two"); log("tee cancel", JSON.stringify(cancelReason));
const errSrc = new ReadableStream({ start(c) { setTimeout(() => c.error(new Error("tee err")), 1); } });
const [e1, e2] = errSrc.tee(); await t("tee err 1", () => e1.getReader().read()); await t("tee err 2", () => e2.getReader().read());
const out = [];
await new ReadableStream({ start(c) { c.enqueue(1); c.enqueue(2); c.close(); } }).pipeTo(new WritableStream({ write(x) { out.push(x); }, close() { out.push("closed"); } }));
log(out.join(","));
const ws = new WritableStream({ write() { throw new Error("dest fail"); } });
let srcCancel;
await t("pipe dest error", () => new ReadableStream({ start(c) { c.enqueue(1); }, cancel(r) { srcCancel = r?.message; } }).pipeTo(ws)); log("src canceled with", srcCancel);
let destAbort;
await t("pipe src error", () => new ReadableStream({ start(c) { c.error(new Error("src fail")); } }).pipeTo(new WritableStream({ abort(r) { destAbort = r?.message; } }))); log("dest aborted with", destAbort);
const pc = []; await new ReadableStream({ start(c) { c.enqueue("k"); c.close(); } }).pipeTo(new WritableStream({ write(x) { pc.push(x); }, close() { pc.push("CLOSE"); } }), { preventClose: true }); log("preventClose", pc.join(","));
const ac = new AbortController();
const slow = new ReadableStream({ pull(c) { return new Promise((r) => setTimeout(() => { try { c.enqueue("tick"); } catch {} r(); }, 5)); }, cancel(r) { log("slow canceled", r?.name); } });
const sink = []; const pp = slow.pipeTo(new WritableStream({ write(x) { sink.push(x); }, abort(r) { log("sink aborted", r?.name); } }), { signal: ac.signal });
await t("pipeTo locked", () => { const s = new ReadableStream(); s.getReader(); return s.pipeTo(new WritableStream()); });
await t("pipeTo bad dest", () => new ReadableStream().pipeTo({}));
await t("pipeThrough bad", () => new ReadableStream().pipeThrough({}));
await t("pipeThrough bad writable", () => new ReadableStream().pipeThrough({ readable: new ReadableStream(), writable: {} }));
await t("pipeTo bad signal", () => new ReadableStream().pipeTo(new WritableStream(), { signal: 5 }));
const piped = new ReadableStream({ start(c) { c.enqueue("q"); c.close(); } }).pipeThrough(new TransformStream({ transform(x, c) { c.enqueue(x + x); } }));
log(await piped.text());
log(await ReadableStream.from(["a", "b"]).text(), await ReadableStream.from((function* () { yield "g"; yield "h"; })()).text());
log(await ReadableStream.from((async function* () { yield "x"; yield "y"; })()).text());
log(await ReadableStream.from(new Set(["s"])).text(), await ReadableStream.from("str").text());
await t("from num", () => ReadableStream.from(1));
await t("from obj", () => ReadableStream.from({}));
await t("from promise values", () => ReadableStream.from([Promise.resolve("pv")]).text());
let returned = false;
const fromIt = ReadableStream.from({ [Symbol.iterator]() { return { next() { return { value: "n", done: false }; }, return() { returned = true; return {}; } }; } });
const fr = fromIt.getReader(); log(res(await fr.read())); await fr.cancel("stop"); log("return called", returned);
// Async iteration.
const itS = new ReadableStream({ start(c) { c.enqueue(1); c.enqueue(2); c.enqueue(3); c.close(); } });
const itr = itS.values(); log(res(await itr.next())); log(res(await itr.return("done"))); log(itS.locked, res(await itr.next()));
const itS2 = new ReadableStream({ start(c) { c.enqueue(1); }, cancel(r) { log("iter cancel", r); } });
const itr2 = itS2.values({ preventCancel: true }); await itr2.next(); await itr2.return(); log("prevent locked", itS2.locked);
const itr3 = new ReadableStream({ cancel(r) { log("iter3 cancel", r); } }).values(); await itr3.return("bye");
const itr4 = new ReadableStream({ start(c) { c.error(new Error("iterr")); } }).values(); await t("iter error", () => itr4.next());
log(Object.keys(Object.getPrototypeOf(itr)).join(","));
await t("values locked", () => { const s = new ReadableStream(); s.getReader(); return s.values(); });
setTimeout(() => ac.abort(new Error("stop piping")), 12); await t("aborted pipe", () => pp); log("ticks>0", sink.length > 0);
{
const bs = new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([1, 2])); c.enqueue(new Uint8Array([3])); c.close(); } });
for await (const chunk of bs) console.log("chunk", [...chunk].join(","));
const s = new ReadableStream({ start(c) { c.enqueue("a"); c.enqueue("b"); c.close(); } });
for await (const v of s) { console.log("v", v); break; }
console.log("locked after break", s.locked);
const h = new Headers({ b: "2", a: "1" }); for (const [k, v] of h) console.log(k, v);
const fd = new FormData(); fd.append("x", "1"); for (const [k, v] of fd) console.log(k, v);
console.log(await new Response(new Blob(["0123456789"]).slice(3, 7).stream()).text());
const piped = new Blob([new Uint8Array([0xe2, 0x82, 0xac, 0x21])]).stream().pipeThrough(new TextDecoderStream());
for await (const t of piped) console.log("decoded", t);
}
