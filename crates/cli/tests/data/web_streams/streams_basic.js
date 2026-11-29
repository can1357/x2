// RUN: %tiers %s
// STDOUT-FILE: streams_basic.out

const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }

let order = [];
const s = new ReadableStream({
  start(c) { order.push("start:" + c.desiredSize); c.enqueue("a"); order.push("ds:" + c.desiredSize); },
  pull(c) { order.push("pull:" + c.desiredSize); c.enqueue("p" + order.length); if (order.length > 6) c.close(); },
  cancel(r) { order.push("cancel:" + r); },
}, { highWaterMark: 2 });
await 0; await 0; await 0;
log(order.join(" "));
const reader = s.getReader();
log(s.locked, res(await reader.read()), res(await reader.read()));
log(order.join(" "));
log(res(await reader.read()), res(await reader.read()), res(await reader.read()));
reader.releaseLock(); log(s.locked);
await t("closed after release", () => reader.closed);
await t("read after release", () => reader.read());
const s2 = new ReadableStream({ start(c) { c.enqueue(1); c.error(new Error("boom")); } });
const r2 = s2.getReader();
await t("read errored", () => r2.read());
await t("closed errored", () => r2.closed);
await t("cancel errored", () => r2.cancel());
const s3 = new ReadableStream({ cancel(r) { log("cancel got", r); return new Promise((res) => setTimeout(res, 5)); } });
await t("cancel", () => s3.cancel("why").then(v => String(v)));
await t("cancel again", () => s3.cancel("again").then(v => String(v)));
await t("text", () => new ReadableStream({ start(c) { c.enqueue("x"); c.enqueue(new Uint8Array([0xe2, 0x82])); c.enqueue(new Uint8Array([0xac])); c.close(); } }).text());
await t("json", () => new ReadableStream({ start(c) { c.enqueue('{"a":'); c.enqueue("[1,2]}"); c.close(); } }).json().then(JSON.stringify));
await t("bytes", () => new ReadableStream({ start(c) { c.enqueue("é"); c.enqueue(new Uint16Array([0x4141])); c.close(); } }).bytes().then(show));
await t("blob", () => new ReadableStream({ start(c) { c.enqueue("blob"); c.close(); } }).blob().then(b => `${b instanceof Blob} ${b.size} ${JSON.stringify(b.type)}`));
await t("text bad chunk", () => new ReadableStream({ start(c) { c.enqueue(5); c.close(); } }).text());
await t("text errored", () => new ReadableStream({ start(c) { c.error(new TypeError("bad")); } }).text());
await t("text locked", () => { const x = new ReadableStream(); x.getReader(); return x.text(); });
const s4 = new ReadableStream({ start(c) { c.enqueue("a"); c.close(); } }); const p4 = s4.text(); log("locked during text", s4.locked); await t("text value", () => p4);
const s5 = new ReadableStream({ start(c) { setTimeout(() => { c.enqueue("late"); c.close(); }, 5); } }); const p5 = s5.text(); log("locked async", s5.locked); await t("late", () => p5); log("after", s5.locked);
log(await collect(new ReadableStream({ start(c) { c.enqueue(1); c.enqueue(2); c.close(); } })));
const strat = new CountQueuingStrategy({ highWaterMark: 3 });
const s6 = new ReadableStream({ start(c) { log("ds6", c.desiredSize); } }, strat);
const s7 = new ReadableStream({ start(c) { log("ds7", c.desiredSize); c.enqueue(new Uint8Array(5)); log("ds7b", c.desiredSize); } }, new ByteLengthQueuingStrategy({ highWaterMark: 16 }));
const s8 = new ReadableStream({ start(c) { c.enqueue("abc"); log("ds8", c.desiredSize); } }, { highWaterMark: 10, size(ch) { return ch.length; } });
await t("size throws", () => new ReadableStream({ start(c) { c.enqueue("x"); } }, { size() { throw new Error("sz"); } }).getReader().read());
await t("size NaN", () => new ReadableStream({ start(c) { c.enqueue("x"); } }, { size() { return NaN; } }).getReader().read());
await t("start throws", () => new ReadableStream({ start() { throw new Error("st"); } }));
await t("start rejects", () => new ReadableStream({ start() { return Promise.reject(new Error("st2")); } }).getReader().read());
await t("pull rejects", () => new ReadableStream({ pull() { return Promise.reject(new Error("pl")); } }).getReader().read());
