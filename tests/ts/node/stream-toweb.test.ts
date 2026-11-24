// Oracle: `node --no-warnings stream-toweb.test.ts` and `x2 stream-toweb.test.ts` print the same stdout.
import { Readable, Writable, Duplex, PassThrough } from "node:stream";
import * as zlib from "node:zlib";
const out = [];
// Readable.toWeb over a byte stream with backpressure, Buffer chunks become Uint8Array copies.
const r = Readable.from([Buffer.from("ab"), Buffer.from("cd")], { objectMode: false });
const chunks = [];
for await (const c of Readable.toWeb(r)) chunks.push(c.constructor.name + ":" + Buffer.from(c).toString());
out.push("readable " + chunks.join(","));
// object mode keeps values.
const objs = [];
for await (const c of Readable.toWeb(Readable.from([1, { a: 2 }]))) objs.push(JSON.stringify(c));
out.push("objects " + objs.join(","));
// error propagates; cancel destroys.
const bad = new Readable({ read() { this.destroy(new Error("boom")); } });
try { for await (const _ of Readable.toWeb(bad)) {} } catch (e) { out.push("error " + e.message); }
const slow = new Readable({ read() {} });
const reader = Readable.toWeb(slow).getReader();
await reader.cancel(new Error("stop"));
out.push("cancel destroyed " + slow.destroyed);
// gunzip through toWeb (cowork-fetch shape).
const gz = zlib.gzipSync(Buffer.from("hello gzip"));
const pt = new PassThrough();
const dec = Readable.toWeb(pt.pipe(zlib.createGunzip()));
pt.end(gz);
out.push("gunzip " + await new Response(dec).text());
// Writable.toWeb: writes, drain backpressure, close waits for finish.
const got = [];
const w = new Writable({ highWaterMark: 2, write(chunk, enc, cb) { got.push(chunk.toString()); setTimeout(cb, 1); } });
const writer = Writable.toWeb(w).getWriter();
for (const s of ["x", "yy", "zzz"]) await writer.write(new TextEncoder().encode(s));
await writer.close();
out.push("writable " + got.join(",") + " finished=" + w.writableFinished);
// abort destroys.
const w2 = new Writable({ write(c, e, cb) { cb(); } });
await Writable.toWeb(w2).abort(new Error("nope"));
out.push("abort destroyed " + w2.destroyed);
// Duplex.toWeb pair.
const d = new PassThrough();
const { readable, writable } = Duplex.toWeb(d);
const wr = writable.getWriter(); await wr.write(new TextEncoder().encode("dup")); await wr.close();
out.push("duplex " + await new Response(readable).text());
// ended stream gives a closed ReadableStream.
const ended = Readable.from([]); ended.resume(); await new Promise(r => ended.on("end", r));
out.push("ended " + (await Readable.toWeb(ended).getReader().read()).done);
try { Readable.toWeb({}); } catch (e) { out.push("bad arg " + e.code); }
console.log(out.join("\n"));
