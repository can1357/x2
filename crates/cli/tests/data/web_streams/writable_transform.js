// RUN: %tiers %s
// STDOUT-FILE: writable_transform.out

const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }
// Writable streams.
const events = [];
const ws = new WritableStream({
  start(c) { events.push("start"); },
  write(chunk, c) { events.push("write:" + chunk); return new Promise((r) => setTimeout(r, 2)); },
  close() { events.push("close"); },
  abort(r) { events.push("abort:" + r); },
}, { highWaterMark: 2 });
const w = ws.getWriter();
log("ds", w.desiredSize, ws.locked);
const p1 = w.write("a"); const p2 = w.write("b"); log("ds2", w.desiredSize); const p3 = w.write("c"); log("ds3", w.desiredSize);
await p1; await p2; await p3; log("ds4", w.desiredSize);
await w.close(); log(events.join(" "));
await t("closed", () => w.closed.then(String));
await t("write after close", () => w.write("x"));
await t("close again", () => w.close());
const ws2 = new WritableStream({ write() { throw new Error("wfail"); } });
const w2 = ws2.getWriter();
await t("write throws", () => w2.write(1));
await t("closed after write error", () => w2.closed);
await t("ready after error", () => w2.ready);
log("ds after error", w2.desiredSize);
const ws3 = new WritableStream({ abort(r) { log("abort sink", r); } });
await t("abort", () => ws3.abort("r1").then(String));
await t("abort locked", () => { const x = new WritableStream(); x.getWriter(); return x.abort(); });
await t("close locked", () => { const x = new WritableStream(); x.getWriter(); return x.close(); });
await t("getWriter twice", () => { const x = new WritableStream(); x.getWriter(); x.getWriter(); });
const ws4 = new WritableStream({ start(c) { c.error(new Error("early")); } });
await t("start error write", () => ws4.getWriter().write(1));
let signalAborted;
const ws5 = new WritableStream({ start(c) { signalAborted = c.signal; }, write() { return new Promise(() => {}); } });
const w5 = ws5.getWriter(); w5.write("x").catch(() => {}); const ab = w5.abort("stop"); log("signal", signalAborted.aborted, String(signalAborted.reason));
const w6 = new WritableStream().getWriter(); w6.releaseLock(); await t("released write", () => w6.write(1)); await t("released ds", () => w6.desiredSize);
await t("sink type", () => new WritableStream({ type: "bytes" }));
await t("ws ctor writer bad", () => new WritableStreamDefaultWriter({}));
const ws7 = new WritableStream({ write(c) { log("ws7", c); } }); const w7 = new WritableStreamDefaultWriter(ws7); await w7.write("direct"); await w7.close();
// Transform streams.
const ts = new TransformStream({ transform(chunk, c) { c.enqueue(chunk.toUpperCase()); c.enqueue("!"); }, flush(c) { c.enqueue("END"); } });
const tw = ts.writable.getWriter(); tw.write("ab"); tw.write("cd"); tw.close();
log(await collect(ts.readable));
const ts2 = new TransformStream(); const tw2 = ts2.writable.getWriter(); log("identity ds", tw2.desiredSize, ts2.readable.locked); tw2.write(1); tw2.close(); log(await collect(ts2.readable));
const ts3 = new TransformStream({ transform() { throw new Error("tfail"); } });
const tw3 = ts3.writable.getWriter();
const rd3 = ts3.readable.getReader().read();
await t("transform throws", () => tw3.write(1));
await t("readable errored", () => rd3);
const ts4 = new TransformStream({ start(c) { c.terminate(); } });
await t("terminated read", () => ts4.readable.getReader().read().then(res));
await t("terminated write", () => ts4.writable.getWriter().write(1));
const ts5 = new TransformStream({ transform(ch, c) { log("ds5", c.desiredSize); c.enqueue(ch); } }, undefined, { highWaterMark: 2 });
const tw5 = ts5.writable.getWriter(); await tw5.write(1); await tw5.write(2); log("tw5 ds", tw5.desiredSize); const rd5 = ts5.readable.getReader(); log(res(await rd5.read())); await 0; log("tw5 ds2", tw5.desiredSize);
await t("readableType", () => new TransformStream({ readableType: "bytes" }));
const ts6 = new TransformStream({ cancel(r) { log("transformer cancel", r); } });
await ts6.readable.cancel("rc"); await t("write after readable cancel", () => ts6.writable.getWriter().write(1));
const ts7 = new TransformStream({ flush() { return Promise.reject(new Error("ffail")); } });
const tw7 = ts7.writable.getWriter(); const rd7 = ts7.readable.getReader().read(); await t("flush rejects", () => tw7.close()); await t("readable after flush", () => rd7);
