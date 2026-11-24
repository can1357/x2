// Oracle: `node --no-warnings webcrypto-subtle.test.ts` and `x2 webcrypto-subtle.test.ts` print the same stdout.
import { webcrypto } from "node:crypto";

const { subtle } = globalThis.crypto;
const text = new TextEncoder().encode("The quick brown fox jumps over the lazy dog");
const hex = (buffer: ArrayBuffer) => Buffer.from(buffer).toString("hex");
/** An algorithm dictionary as JSON with sorted keys (engines order them differently). */
const algorithm = (key: CryptoKey) => JSON.stringify(key.algorithm, ["name", "hash", "length"].sort());

/** Prints the outcome of `run`: its result, or its error's class, name and message. */
async function show(label: string, run: () => Promise<unknown>): Promise<void> {
	try {
		const result = await run();
		console.log(label, result instanceof ArrayBuffer ? `ArrayBuffer ${hex(result)}` : result);
	} catch (error) {
		if (!(error instanceof Error)) throw error;
		console.log(label, "rejects", error instanceof DOMException ? "DOMException" : error.constructor.name, error.name);
	}
}

console.log(subtle === webcrypto.subtle, subtle instanceof SubtleCrypto, Object.prototype.toString.call(subtle));
for (const name of ["SHA-1", "SHA-256", "sha-384", { name: "SHA-512" }]) {
	await show(`digest ${JSON.stringify(name)}`, () => subtle.digest(name, text));
}
await show("digest view", () => subtle.digest("SHA-256", new DataView(text.buffer, 4, 5)));
await show("digest empty", () => subtle.digest("SHA-256", new ArrayBuffer(0)));
await show("digest MD5", () => subtle.digest("MD5", text));
await show("digest string", () => subtle.digest("SHA-256", "text" as unknown as BufferSource));

const raw = new TextEncoder().encode("secret key");
const key = await subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-256" }, true, ["sign", "verify"]);
console.log(key instanceof CryptoKey, key.type, key.extractable, algorithm(key), JSON.stringify(key.usages), Object.prototype.toString.call(key));
const signature = await subtle.sign("HMAC", key, text);
console.log("sign", hex(signature));
console.log("verify", await subtle.verify("HMAC", key, signature, text), await subtle.verify({ name: "HMAC" }, key, signature, raw));
await show("export raw", () => subtle.exportKey("raw", key));
const jwk = await subtle.exportKey("jwk", key);
console.log("export jwk", JSON.stringify(jwk, Object.keys(jwk).sort()));
const fromJwk = await subtle.importKey("jwk", jwk, { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
console.log("jwk round trip", fromJwk.extractable, JSON.stringify(fromJwk.usages), await subtle.verify("HMAC", fromJwk, signature, text));
await show("export non-extractable", () => subtle.exportKey("raw", fromJwk));
await show("sign without usage", () => subtle.sign("HMAC", fromJwk, text));
const sha1 = await subtle.importKey("raw", raw, { name: "HMAC", hash: { name: "SHA-1" } }, false, ["sign"]);
console.log("sha1 key", algorithm(sha1));
await show("sha1 sign", () => subtle.sign("HMAC", sha1, text));
await show("explicit length", async () => algorithm(await subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-512", length: 80 }, false, ["sign"])));
await show("short length", () => subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-512", length: 72 }, false, ["sign"]));
await show("long length", () => subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-512", length: 88 }, false, ["sign"]));

const generated = await subtle.generateKey({ name: "HMAC", hash: "SHA-384" }, true, ["sign"]);
console.log("generated", generated.type, algorithm(generated), (await subtle.exportKey("raw", generated)).byteLength);
const sized = await subtle.generateKey({ name: "HMAC", hash: "SHA-256", length: 128 }, true, ["sign"]);
console.log("generated 128", algorithm(sized), (await subtle.exportKey("raw", sized)).byteLength);
await show("jwk wrong kty", () => subtle.importKey("jwk", { ...jwk, kty: "RSA" }, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]));
await show("jwk wrong alg", () => subtle.importKey("jwk", { ...jwk, alg: "HS512" }, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]));
await show("jwk ext false", () => subtle.importKey("jwk", { ...jwk, ext: false }, { name: "HMAC", hash: "SHA-256" }, true, ["sign"]));

await show("import bad usage", () => subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-256" }, false, ["encrypt"]));
await show("import no hash", () => subtle.importKey("raw", raw, { name: "HMAC" } as HmacImportParams, false, ["sign"]));
await show("import empty", () => subtle.importKey("raw", new Uint8Array(0), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]));
await show("import bad format", () => subtle.importKey("spki" as "raw", raw, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]));
await show("generate empty usages", () => subtle.generateKey({ name: "HMAC", hash: "SHA-256" }, false, []));
await show("sign wrong algorithm", () => subtle.sign("RSASSA-PKCS1-v1_5", key, text));
await show("CryptoKey constructor", async () => Reflect.construct(CryptoKey, []));
