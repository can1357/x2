// RUN: %tiers %s
// STDOUT-FILE: request.out

import { METHODS } from "node:http";

const url = "http://127.0.0.1:80/path/../request#hash";
function stream() { return new ReadableStream({ start(c) { c.enqueue(new Uint8Array([97, 98])); c.close(); } }); }
async function show(label, fn) {
    try { console.log(label, JSON.stringify(await fn())); }
    catch (error) { console.log(label, error.name, error.code ?? "", error.message); }
}
const ac = new AbortController();
const r = new Request(url, { method: "post", headers: { z: "a" }, body: new URLSearchParams("a=b"), signal: ac.signal, mode: "no-cors", redirect: "manual", cache: "reload" });
console.log(r.url, r.method, r.mode, r.redirect, r.cache, r.credentials, r.headers.get("content-type"));
const a = new Request(r), b = r.clone();
a.headers.set("z", "copy");
ac.abort("stopped");
console.log(r.headers.get("z"), b.headers.get("z"), a.signal === ac.signal, b.signal.reason);
console.log(await a.text(), await b.text(), await r.text(), r.bodyUsed);
await show("used clone", () => r.clone());
await show("used body", () => r.text());
await show("relative", () => new Request("/bad"));
await show("bad headers", () => new Request(url, { headers: { "not a token": "x" } }));
await show("bad signal", () => new Request(url, { signal: {} }));
await show("bad redirect", () => new Request(url, { redirect: "yes" }));
for (const method of ["GET", "HEAD"]) {
    const req = new Request(url, { method, body: "x" });
    await show(method + " dispatch", () => fetch(req));
    console.log(method, await new Request(url, { method, body: "x" }).text());
}
METHODS.push("CUSTOM");
METHODS.splice(METHODS.indexOf("PATCH"), 1);
console.log(new Request(url, { method: "CUSTOM" }).method, new Request(url, { method: "patch" }).method);
for (const [label, value] of [["memory", "ab"], ["stream", stream()]]) {
    const req = new Request(url, { method: "POST", body: value });
    req.body.getReader().releaseLock();
    console.log("after release", label, req.bodyUsed);
    await show("after release text " + label, () => req.text());
}
const mem = new Request(url, { body: "tee" });
void mem.body;
const memClone = mem.clone();
memClone.body.getReader().releaseLock();
console.log("teed memory", memClone.bodyUsed, mem.bodyUsed, await mem.text());
const src = new Request(url, { method: "POST", body: stream() });
const copy = new Request(src), clone = src.clone();
console.log("tee", await src.text(), await copy.text(), await clone.text());
const locked = stream();
const reader = locked.getReader();
await show("locked init", () => new Request(url, { body: locked }));
reader.releaseLock();
const owner = new Request(url, { body: locked });
const ownerReader = owner.body.getReader();
await show("locked clone", () => owner.clone());
await show("locked copy", () => new Request(owner));
await ownerReader.read();
ownerReader.releaseLock();
console.log("disturbed", owner.bodyUsed, new Request(owner).bodyUsed);
await show("disturbed init", () => new Request(url, { body: locked }));
