// Oracle: `node --no-warnings zlib-streams.test.ts` and `x2 zlib-streams.test.ts` print the same stdout.
import * as zlib from "node:zlib";
import { pipeline, Readable, Writable } from "node:stream";
const out = [];
const text = Buffer.from("hello zlib streams ".repeat(2000));
function collect(stream, input, { split = 1000 } = {}) {
  return new Promise((resolve) => {
    const chunks = [];
    stream.on("data", (c) => chunks.push(c));
    stream.on("error", (e) => resolve({ error: `${e.code} ${e.errno} ${e.message}` }));
    stream.on("end", () => resolve({ data: Buffer.concat(chunks), sizes: chunks.map((c) => c.length) }));
    for (let i = 0; i < input.length; i += split) stream.write(input.subarray(i, i + split));
    stream.end();
  });
}
for (const [enc, dec, name] of [["createGzip", "createGunzip", "gzip"], ["createDeflate", "createInflate", "deflate"], ["createDeflateRaw", "createInflateRaw", "raw"], ["createGzip", "createUnzip", "unzip-gz"], ["createDeflate", "createUnzip", "unzip-zlib"], ["createBrotliCompress", "createBrotliDecompress", "brotli"]]) {
  const c = await collect(zlib[enc](), text);
  const d = await collect(zlib[dec](), c.data, { split: 7 });
  out.push(`${name} roundtrip=${d.data?.equals(text)} max=${Math.max(...d.sizes)} sync-compat=${zlib[name === "brotli" ? "brotliDecompressSync" : name === "raw" ? "inflateRawSync" : name === "deflate" || name === "unzip-zlib" ? "inflateSync" : "gunzipSync"](c.data).equals(text)}`);
}
// concatenated gzip members split across writes, trailing zero padding
const two = Buffer.concat([zlib.gzipSync("ab"), zlib.gzipSync("cd"), Buffer.alloc(3)]);
out.push("members " + (await collect(zlib.createGunzip(), two, { split: 5 })).data.toString());
// truncated input
const gz = zlib.gzipSync(text);
out.push("truncated " + (await collect(zlib.createGunzip(), gz.subarray(0, gz.length - 10))).error);
out.push("truncated sync-flush len " + (await collect(zlib.createGunzip({ finishFlush: zlib.constants.Z_SYNC_FLUSH }), gz.subarray(0, gz.length - 10))).data.length);
out.push("corrupt " + (await collect(zlib.createGunzip(), Buffer.from("not gzip data at all"))).error);
out.push("brotli corrupt " + (await collect(zlib.createBrotliDecompress(), Buffer.from("not brotli data at all!!"))).error);
out.push("brotli truncated " + (await collect(zlib.createBrotliDecompress(), zlib.brotliCompressSync(text).subarray(0, 30))).error);
// chunkSize splits output; bytesWritten counts input
const small = zlib.createInflate({ chunkSize: 64 });
const r = await collect(small, zlib.deflateSync(text));
out.push(`chunkSize max=${Math.max(...r.sizes)} bytesWritten=${small.bytesWritten}`);
// flush() emits a decodable prefix
const g = zlib.createGzip();
const pieces = [];
g.on("data", (c) => pieces.push(c));
g.write("partial ");
await new Promise((res) => g.flush(res));
out.push("flush prefix " + zlib.gunzipSync(Buffer.concat(pieces), { finishFlush: zlib.constants.Z_SYNC_FLUSH }).toString());
g.end();
// brotli one-shot and params
out.push("brotli sync " + zlib.brotliDecompressSync(zlib.brotliCompressSync("xyz", { params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 4 } })).toString());
try { zlib.createBrotliCompress({ params: { 99: 1 } }); } catch (e) { out.push(`bad param ${e.code} ${e.message}`); }
try { zlib.createGzip({ chunkSize: 10 }); } catch (e) { out.push(`bad chunk ${e.code}`); }
await new Promise((res) => zlib.brotliCompress("cb", (err, buf) => { out.push("brotli cb " + zlib.brotliDecompressSync(buf)); res(); }));
// pipeline
const sink = []; 
await new Promise((res, rej) => pipeline(Readable.from([zlib.gzipSync("piped")]), zlib.createGunzip(), new Writable({ write(c, e, cb) { sink.push(c); cb(); } }), (e) => (e ? rej(e) : res())));
out.push("pipeline " + Buffer.concat(sink));
console.log(out.join("\n"));
