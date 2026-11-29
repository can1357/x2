// RUN: %tiers %s
// STDOUT-FILE: byte_streams.out

const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }
// Byte streams.
const bs = new ReadableStream({ type: "bytes", start(c) { log("bs start", c.desiredSize, c.byobRequest); }, pull(c) { const req = c.byobRequest; log("pull byobRequest", req === null ? "null" : req.view.byteLength); if (req) { req.view[0] = 7; req.view[1] = 8; req.respond(2); } else { c.enqueue(new Uint8Array([1, 2, 3])); } } });
const br = bs.getReader({ mode: "byob" });
log(res(await br.read(new Uint8Array(4))));
const view = new Uint16Array(2);
const rr = await br.read(view); log(res(rr), view.byteLength, rr.value.buffer === view.buffer);
br.releaseLock();
const dr = bs.getReader(); log(res(await dr.read()));
await t("byob on default stream", () => new ReadableStream().getReader({ mode: "byob" }));
await t("byob read no view", () => new ReadableStream({ type: "bytes" }).getReader({ mode: "byob" }).read());
await t("byob zero view", () => new ReadableStream({ type: "bytes" }).getReader({ mode: "byob" }).read(new Uint8Array(0)));
await t("bytes enqueue string", () => new ReadableStream({ type: "bytes", start(c) { c.enqueue("x"); } }));
await t("bytes size fn", () => new ReadableStream({ type: "bytes" }, { size() { return 1; } }));
await t("bad type", () => new ReadableStream({ type: "nope" }));
const u = new Uint8Array([9, 9]);
new ReadableStream({ type: "bytes", start(c) { c.enqueue(u); } });
log("enqueue detaches", u.byteLength);
const auto = new ReadableStream({ type: "bytes", autoAllocateChunkSize: 8, pull(c) { const v = c.byobRequest.view; log("auto view", v.byteLength); v.set([5, 6]); c.byobRequest.respond(2); c.close(); } });
log(await collect(auto));
const closeByob = new ReadableStream({ type: "bytes", start(c) { c.close(); } }).getReader({ mode: "byob" });
log(res(await closeByob.read(new Uint8Array(3))));
const minS = new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([1])); setTimeout(() => { c.enqueue(new Uint8Array([2, 3])); }, 2); } });
log(res(await minS.getReader({ mode: "byob" }).read(new Uint8Array(4), { min: 3 })));
const [b1, b2] = new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([1, 2])); c.enqueue(new Uint8Array([3])); c.close(); } }).tee();
log(await collect(b1), await collect(b2));
log(await new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([104, 105])); c.close(); } }).text());
const it = new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([1])); c.enqueue(new Uint8Array([2])); c.close(); } }).values();
for (let r = await it.next(); !r.done; r = await it.next()) log("iter", show(r.value));
const rs = new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([1, 2, 3, 4])); c.close(); } });
const r3 = rs.getReader({ mode: "byob" });
log(res(await r3.read(new Uint8Array(3))), res(await r3.read(new Uint8Array(3))), res(await r3.read(new Uint8Array(3))));
const rm = new ReadableStream({ type: "bytes", start(c) { c.enqueue(new Uint8Array([1])); c.enqueue(new Uint8Array([2])); } }).getReader();
await 0; const many = rm.readMany(); log(many instanceof Promise, JSON.stringify(many.value?.map(show)), many.size, many.done);
