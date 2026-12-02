// Oracle: bun and x2 print identical stdout for this file.
// `Bun` members whose values or dependencies load on first use: each must be present before
// that use and correct on it.
import * as bunNamespace from "bun";
import { main } from "bun";

// `main`: listed before its first read; the import binding is the first read.
console.log(Object.keys(bunNamespace).includes("main"), "main" in bunNamespace);
console.log(typeof main, main === Bun.main, main === bunNamespace.main, main.endsWith(".test.ts"));

// Blobs made before the MIME registry loads still know their type.
console.log(Bun.stdout.type, Bun.stderr.type, Bun.file("/tmp/x.json").type, Bun.file("/tmp/x.unknownext").type);
console.log(new Blob(["abc"], { type: "text/plain" }).slice(1).type, new Blob(["abc"], { type: "foo/bar" }).slice(1).type);
console.log(new Response(new Blob(["abc"], { type: "application/json" })).headers.get("content-type"));

// An `Image` is a Fetch body; PNG coding loads `node:zlib`.
const png = Uint8Array.from(atob("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="), c => c.charCodeAt(0));
const response = new Response(new Bun.Image(png));
console.log(response.headers.get("content-type"), (await response.bytes()).subarray(1, 4).toString());
const metadata = await new Bun.Image(png).metadata();
console.log(metadata.width, metadata.height, metadata.format);

// The console formatter reads Fetch internals.
console.log(Bun.inspect(new Response("hi")));

// `Bun.serve` loads `node:http` with its first server.
const server = Bun.serve({ port: 0, fetch: async request => new Response(`echo:${await request.text()}`) });
const reply = await fetch(`http://127.0.0.1:${server.port}/`, { method: "POST", body: "hey" });
console.log(reply.status, await reply.text(), reply.headers.get("content-type"));
server.stop(true);
