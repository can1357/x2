// Oracle: `node --no-warnings tests/ts/node/lazy-exports.test.ts` and `x2 tests/ts/node/lazy-exports.test.ts` print the same stdout.
// Exports and dependencies the runtime computes or loads on first use instead of at import:
// each must be present before that use and correct on it.
import * as tlsNamespace from "node:tls";
import tls, { rootCertificates } from "node:tls";
import assert from "node:assert";
import * as fs from "node:fs";
import * as url from "node:url";

// `tls.rootCertificates`: listed before its first read; the import binding is the first read.
console.log(Object.keys(tlsNamespace).includes("rootCertificates"), "rootCertificates" in tlsNamespace);
console.log(Array.isArray(rootCertificates), rootCertificates.length > 0, Object.isFrozen(rootCertificates));
console.log(rootCertificates.every(pem => pem.startsWith("-----BEGIN CERTIFICATE-----\n")));
const descriptor = Object.getOwnPropertyDescriptor(tlsNamespace, "rootCertificates");
console.log(descriptor?.value === rootCertificates, descriptor?.writable, descriptor?.enumerable, descriptor?.configurable);
console.log(tlsNamespace.rootCertificates === rootCertificates, tls.rootCertificates === rootCertificates);

// Failure messages load the terminal probe.
const message = (f: () => void) => { try { f(); return "no error"; } catch (error) { return (error as Error).message; } };
console.log(message(() => assert.strictEqual("abc", "abd")));
console.log(message(() => assert.deepStrictEqual({ a: 1, b: [1, 2] }, { a: 1, b: [1, 3] })));
console.log(message(() => assert(typeof rootCertificates === "number")));

// Percent-decoding and legacy queries load `node:querystring`; IDNA loads Unicode data.
console.log(new URLSearchParams("a=%41b&c=d%20e&f=%zz").toString(), new URLSearchParams("x=%E2%9C%93").get("x"));
console.log(JSON.stringify(url.parse("http://h/p?q=1&r=a%20b", true).query), url.format({ protocol: "http", host: "h", query: { a: 1, b: "c d" } }));
console.log(url.domainToASCII("ＥＸＡＭＰＬＥ.com"), url.domainToUnicode("xn--fiq228c.com"));

// `FileHandle.readLines` loads `node:readline`.
const file = `${fs.mkdtempSync("/tmp/lazy-exports-")}/lines.txt`;
fs.writeFileSync(file, "one\ntwo\r\nthree");
const handle = await fs.promises.open(file);
const lines: string[] = [];
for await (const line of handle.readLines()) lines.push(line);
await handle.close();
fs.rmSync(file);
console.log(JSON.stringify(lines));
