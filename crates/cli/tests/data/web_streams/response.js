// RUN: %tiers %s
// STDOUT-FILE: response.out

const show = (v) => typeof v === "string" ? JSON.stringify(v) : v instanceof Uint8Array ? `u8[${[...v]}]` : ArrayBuffer.isView(v) ? `${[[Uint16Array,"Uint16Array"],[DataView,"DataView"],[Int8Array,"Int8Array"],[Uint32Array,"Uint32Array"],[Float64Array,"Float64Array"]].find(([C]) => v instanceof C)?.[1]}[${[...new Uint8Array(v.buffer, v.byteOffset, v.byteLength)]}]` : String(v);
const res = (r) => `{done:${r.done}, value:${show(r.value)}}`;
async function collect(stream) { const r = stream.getReader(); const out = []; for (;;) { const x = await r.read(); if (x.done) break; out.push(show(x.value)); } return out.join(","); }
const log = (...a) => console.log(...a);
const err = (e) => `${e?.name}: ${e?.message}${e?.code ? " [" + e.code + "]" : ""}`;
async function t(label, f) { try { log(label, "=>", await f()); } catch (e) { log(label, "!!", err(e)); } }
const r = new Response("abc", { status: 201, statusText: "Made", headers: { a: "1" } });
log(r.status, r.statusText, r.ok, r.type, JSON.stringify(r.url), r.redirected, r.bodyUsed, r.body instanceof ReadableStream, r.bodyUsed);
await t("text", () => r.text()); await t("text again", () => r.text()); log(r.bodyUsed);
for (const st of [99, 600, 204, 101, "250", 200.7]) await t("status " + st, () => new Response(null, { status: st }).status);
await t("204 with body", () => new Response("x", { status: 204 }).status);
await t("statusText newline", () => new Response("", { statusText: "a\nb" }).statusText);
const e = Response.error(); log(e.type, e.status, e.ok, JSON.stringify(e.statusText), e.body, e.bodyUsed);
const red = Response.redirect("http://x.com/a", 301); log(red.status, red.headers.get("location"), red.type, red.body);
await t("redirect bad status", () => Response.redirect("http://x", 200));
await t("redirect rel", () => Response.redirect("/rel").headers.get("location"));
await t("redirect default", () => Response.redirect("http://x").status);
await t("redirect obj", () => Response.redirect("http://x", { status: 307, headers: { a: "b" } }).headers.get("a"));
const j = Response.json({ x: [1] }); log(await j.text(), j.status, j.headers.get("content-type"));
await t("json undefined", () => Response.json(undefined));
await t("json no args", () => Response.json().text());
await t("json init", () => JSON.stringify([...Response.json(1, { status: 201, headers: { "content-type": "zz" } }).headers]));
log(new Response().body, JSON.stringify(await new Response().text()), new Response(null).bodyUsed, (await new Response(undefined).arrayBuffer()).byteLength);
const c = new Response("clone me"); const c2 = c.clone(); log(await c.text(), await c2.text());
await t("clone used", async () => { const x = new Response("a"); await x.text(); return x.clone(); });
const sc = new Response(new ReadableStream({ start(cc) { cc.enqueue("s1"); cc.enqueue(new Uint8Array([33])); cc.close(); } })); const sc2 = sc.clone(); log(await sc.text(), await sc2.text());
await t("stream text", () => new Response(new ReadableStream({ start(cc) { cc.enqueue("str"); cc.enqueue(new Uint8Array([33])); cc.close(); } })).text());
await t("bytes", () => new Response("é").bytes().then(show));
await t("arrayBuffer", () => new Response("é").arrayBuffer().then((b) => b.byteLength));
await t("json", () => new Response('{"a":1}').json().then(JSON.stringify));
await t("blob type default", () => new Response("hi").blob().then((b) => JSON.stringify(b.type)));
await t("blob type header", () => new Response("hi", { headers: { "content-type": "Foo/Bar" } }).blob().then((b) => JSON.stringify(b.type)));
await t("blob type blob", () => new Response(new Blob(["x"], { type: "a/b" })).blob().then((b) => JSON.stringify(b.type)));
await t("blob of bytes", () => new Response(new Uint8Array([1])).blob().then((b) => JSON.stringify(b.type) + b.size));
await t("body then text", async () => { const x = new Response("q"); x.body; return [x.bodyUsed, await x.text()].join(); });
await t("locked body", async () => { const x = new Response("q"); x.body.getReader(); return await x.text(); });
await t("disturbed body", async () => { const x = new Response("q"); await x.body.getReader().read(); return [x.bodyUsed, await x.text()].join(); });
await t("textStream", async () => { const ts = new Response("hello").textStream(); return [ts instanceof ReadableStream, await ts.text()].join(); });
await t("init bad", () => new Response("", 5));
log(JSON.stringify([...new Response("", { headers: [["a", "1"]] }).headers]));
await t("blob body", () => new Response(new Blob(["blob!"])).text());
await t("ab body", () => new Response(new Uint8Array([104, 105]).buffer).text());
await t("usp body", () => new Response(new URLSearchParams({ a: "b c" })).text());
await t("number body", () => new Response(123).text());
await t("obj body", () => new Response({}).text());
await t("asyncgen body", () => new Response((async function* () { yield "a"; yield new Uint8Array([98]); })()).text());
await t("gen fn body", () => new Response(async function* () { yield "q"; }).text());
await t("dataview body", () => new Response(new DataView(new Uint8Array([65, 66]).buffer, 1)).text());
await t("bom text", () => new Response(new Uint8Array([0xef, 0xbb, 0xbf, 65])).text());
await t("locked stream body", () => { const s = new ReadableStream(); s.getReader(); return new Response(s); });
const u8 = new Uint8Array([65]); const ru = new Response(u8); u8[0] = 66; log(await ru.text());
for (const [label, body] of [["string", "x"], ["blob typed", new Blob(["x"], { type: "a/b" })], ["file", new File(["x"], "f.txt")], ["usp", new URLSearchParams("a=1")], ["bytes", new Uint8Array(1)], ["stream", new ReadableStream()]]) log("ct", label, new Response(body).headers.get("content-type"));
const late = new Response(new Blob(["x"], { type: "a/b" })); await late.text(); log("late ct", late.headers.get("content-type"));
{ const r = new Response("Hello"); const body = r.body; await r.arrayBuffer(); console.log(body.locked);
try { await body.blob() } catch (e) { console.log(e.code, e.message) }
try { await body.text() } catch (e) { console.log(e.code, e.message) } }
const s = new ReadableStream({ start(c) { c.enqueue("a"); c.close(); } }); await s.text(); console.log("after text locked", s.locked);
try { await s.text() } catch (e) { console.log(e.code, e.message) }
const s2 = new ReadableStream({ start(c) { c.enqueue("a"); } }); const rd = s2.getReader(); await rd.read(); rd.releaseLock(); try { console.log(await Promise.race([s2.text(), new Promise(r => setTimeout(() => r("pending"), 20))])) } catch (e) { console.log("disturbed", e.code, e.message) }
const r3 = new Response(new ReadableStream({ start(c) { c.enqueue("x"); c.close(); } })); const b3 = r3.body; await r3.text(); console.log("r3 locked", b3.locked);
