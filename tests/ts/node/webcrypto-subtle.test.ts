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


// ---------------------------------------------------------------------------------------
// AES-GCM: deterministic vectors (fixed key, iv and additional data), tag truncation and
// authentication failure.

/** An RSA algorithm dictionary as JSON (its property order matches Node's). */
const rsaAlgorithm = (key: CryptoKey) => JSON.stringify(key.algorithm);

const gcm = await subtle.importKey("raw", Buffer.from("000102030405060708090a0b0c0d0e0f", "hex"), { name: "AES-GCM" }, true, ["encrypt", "decrypt"]);
console.log("gcm key", algorithm(gcm), gcm.type, gcm.extractable, JSON.stringify(gcm.usages));
const gcmIv = Buffer.from("0f0e0d0c0b0a09080706050403020100", "hex");
const gcmAad = Buffer.from("aabbccdd", "hex");
const gcmText = new TextEncoder().encode("Hello, Web Crypto!");
const gcmCipher = await subtle.encrypt({ name: "AES-GCM", iv: gcmIv, additionalData: gcmAad, tagLength: 128 }, gcm, gcmText);
console.log("gcm encrypt", hex(gcmCipher));
console.log("gcm decrypt", Buffer.from(await subtle.decrypt({ name: "AES-GCM", iv: gcmIv, additionalData: gcmAad, tagLength: 128 }, gcm, gcmCipher)).toString("utf8"));
const gcm96 = await subtle.encrypt({ name: "AES-GCM", iv: gcmIv, tagLength: 96 }, gcm, gcmText);
console.log("gcm tag 96", hex(gcm96));
console.log("gcm tag 96 decrypt", hex(await subtle.decrypt({ name: "AES-GCM", iv: gcmIv, tagLength: 96 }, gcm, gcm96)));
const tampered = new Uint8Array(gcmCipher.slice(0));
tampered[tampered.length - 1] ^= 1;
await show("gcm tampered tag", () => subtle.decrypt({ name: "AES-GCM", iv: gcmIv, additionalData: gcmAad, tagLength: 128 }, gcm, tampered));
await show("gcm bad tag length", () => subtle.encrypt({ name: "AES-GCM", iv: gcmIv, tagLength: 100 }, gcm, gcmText));
await show("gcm short ciphertext", () => subtle.decrypt({ name: "AES-GCM", iv: gcmIv, tagLength: 128 }, gcm, new Uint8Array(4)));
await show("gcm missing iv", () => subtle.encrypt({ name: "AES-GCM" }, gcm, gcmText));
console.log("gcm raw", hex(await subtle.exportKey("raw", gcm)));
const gcmJwk = await subtle.exportKey("jwk", gcm);
console.log("gcm jwk", JSON.stringify(gcmJwk, Object.keys(gcmJwk).sort()));
const gcmFromJwk = await subtle.importKey("jwk", gcmJwk, { name: "AES-GCM" }, true, ["decrypt"]);
console.log("gcm jwk round trip", algorithm(gcmFromJwk), Buffer.from(await subtle.decrypt({ name: "AES-GCM", iv: gcmIv, additionalData: gcmAad }, gcmFromJwk, gcmCipher)).toString("utf8"));
await show("gcm jwk wrong alg", () => subtle.importKey("jwk", { ...gcmJwk, alg: "A128CBC" }, { name: "AES-GCM" }, true, ["decrypt"]));
await show("gcm import short key", () => subtle.importKey("raw", new Uint8Array(15), { name: "AES-GCM" }, true, ["encrypt"]));
await show("gcm generate bad length", () => subtle.generateKey({ name: "AES-GCM", length: 100 }, true, ["encrypt"]));
await show("gcm generate bad usage", () => subtle.generateKey({ name: "AES-GCM", length: 256 }, true, ["sign"]));

// ---------------------------------------------------------------------------------------
// AES-CBC, AES-CTR and AES-KW.

const cbc = await subtle.importKey("raw", Buffer.from("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f", "hex"), { name: "AES-CBC" }, true, ["encrypt", "decrypt"]);
const cbcIv = Buffer.from("101112131415161718191a1b1c1d1e1f", "hex");
const cbcCipher = await subtle.encrypt({ name: "AES-CBC", iv: cbcIv }, cbc, gcmText);
console.log("cbc encrypt", hex(cbcCipher));
console.log("cbc decrypt", Buffer.from(await subtle.decrypt({ name: "AES-CBC", iv: cbcIv }, cbc, cbcCipher)).toString("utf8"));
console.log("cbc jwk", JSON.stringify(await subtle.exportKey("jwk", cbc), ["alg", "k", "kty"].sort()));
await show("cbc short iv", () => subtle.encrypt({ name: "AES-CBC", iv: new Uint8Array(8) }, cbc, gcmText));
await show("cbc bad length", () => subtle.decrypt({ name: "AES-CBC", iv: cbcIv }, cbc, new Uint8Array(20)));

const ctr = await subtle.importKey("raw", new Uint8Array(16).fill(3), { name: "AES-CTR" }, true, ["encrypt", "decrypt"]);
const counter = new Uint8Array(16);
counter[15] = 5;
const ctrCipher = await subtle.encrypt({ name: "AES-CTR", counter, length: 64 }, ctr, gcmText);
console.log("ctr encrypt", hex(ctrCipher));
console.log("ctr decrypt", Buffer.from(await subtle.decrypt({ name: "AES-CTR", counter, length: 64 }, ctr, ctrCipher)).toString("utf8"));
await show("ctr bad length", () => subtle.encrypt({ name: "AES-CTR", counter, length: 200 }, ctr, gcmText));

const kw = await subtle.importKey("raw", new Uint8Array(32).fill(4), { name: "AES-KW" }, true, ["wrapKey", "unwrapKey"]);
const wrapped = await subtle.wrapKey("raw", gcm, kw, { name: "AES-KW" });
console.log("kw wrap", hex(wrapped));
const unwrapped = await subtle.unwrapKey("raw", wrapped, kw, { name: "AES-KW" }, { name: "AES-GCM" }, true, ["decrypt"]);
console.log("kw unwrap", algorithm(unwrapped), Buffer.from(await subtle.decrypt({ name: "AES-GCM", iv: gcmIv, additionalData: gcmAad }, unwrapped, gcmCipher)).toString("utf8"));

// ---------------------------------------------------------------------------------------
// RSA: a fixed imported PKCS#8 key (PKCS#1 v1.5 signatures are deterministic) and the
// JWK/PKCS#8/SPKI export round trips.

const pkcs8 = Buffer.from("MIICdwIBADANBgkqhkiG9w0BAQEFAASCAmEwggJdAgEAAoGBAOlh0/Uc/drqYy90lfMTOmQnNsEKD+YNacidR3F0siJQqcWz6dk0xC99P4GQ6/X7DzSnpVSC6UEvFyaIt4YpoqDjGqX3AtbcPbJjyso6vFqxiq3GNcallov1YuDLIUndi6JOHiz8oFER74z9IbSjS50NqHAztJm/xWxEpFK5a3evAgMBAAECgYEAtPwHilMkTgtsRZXs3ycvJhH+9S6fa7FFMq09hS+RIOla7xV5qNaxuX4wrIK9afF7NkM4BFTNHJ6vHlPxtpo9IXo+nIUKSWvdeal9Zm7Cvsv87H5XZXcsZCKCiujF2ny8bj/S2T/HoaBX6TqwNqQNxVRMQn2DYFfOIOs3h6lOJ4ECQQD2JHuLhP83ZZJnTkGcxGOfPjV9rPqZ3Amy+ZMY5FEtd/sxKDwRkMVqHyuQre8fTW0TklsddwcKcD/8541PgXPBAkEA8rqF0IlcH6dvDHGSxqwk4AUXhP6/G5Int94pcAwGVI7s8OaaT/bcm1G9flta6McpClz4bASNz7WmVQsJviAHbwJBANdi7UkVRE8xbn8/l2Ka56H9ScmDiHcCeOpIQlPR1sc26nQFhSrJyDYouHKOAWUe14f81gZelaaouxWPebRMzwECQAe6xt4gMa3UYCXuS/VFsBruLpSOpDlViyxAx+MIjv8MWiFFxq47N0U+8iDe+eMlzHnHAiY2cumlaDmXE2VZkcMCQCXyJr9aCASOqkjwUSpbgn9gPdMA/lPRtPgPn8zy7XB7Dcc1U0RTH3AoNI5A++ooi0Dg0J8nO6Z6sUEc21F3F/U=", "base64");
const spki = Buffer.from("MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDpYdP1HP3a6mMvdJXzEzpkJzbBCg/mDWnInUdxdLIiUKnFs+nZNMQvfT+BkOv1+w80p6VUgulBLxcmiLeGKaKg4xql9wLW3D2yY8rKOrxasYqtxjXGpZaL9WLgyyFJ3YuiTh4s/KBREe+M/SG0o0udDahwM7SZv8VsRKRSuWt3rwIDAQAB", "base64");
const rsaMessage = new TextEncoder().encode("The quick brown fox jumps over the lazy dog");
const rsaPrivate = await subtle.importKey("pkcs8", pkcs8, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["sign"]);
console.log("rsa private", rsaPrivate.type, JSON.stringify(rsaPrivate.usages), rsaAlgorithm(rsaPrivate));
const rsaPublic = await subtle.importKey("spki", spki, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["verify"]);
console.log("rsa public", rsaPublic.type, JSON.stringify(rsaPublic.usages), rsaAlgorithm(rsaPublic));
const rsaSignature = await subtle.sign({ name: "RSASSA-PKCS1-v1_5" }, rsaPrivate, rsaMessage);
console.log("rsa sign", hex(rsaSignature));
console.log("rsa verify", await subtle.verify({ name: "RSASSA-PKCS1-v1_5" }, rsaPublic, rsaSignature, rsaMessage));
console.log("rsa verify bad", await subtle.verify({ name: "RSASSA-PKCS1-v1_5" }, rsaPublic, rsaSignature, new TextEncoder().encode("The quick brown fox jumps over the lazy doG")));
const rsaPkcs8 = await subtle.exportKey("pkcs8", rsaPrivate);
console.log("rsa pkcs8 round trip", hex(await subtle.sign({ name: "RSASSA-PKCS1-v1_5" }, await subtle.importKey("pkcs8", rsaPkcs8, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["sign"]), rsaMessage)));
const rsaSpki = await subtle.exportKey("spki", rsaPublic);
console.log("rsa spki round trip", await subtle.verify({ name: "RSASSA-PKCS1-v1_5" }, await subtle.importKey("spki", rsaSpki, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["verify"]), rsaSignature, rsaMessage));
const rsaPrivateJwk = await subtle.exportKey("jwk", rsaPrivate);
console.log("rsa jwk keys", Object.keys(rsaPrivateJwk).sort().join(","));
const rsaPublicJwk = await subtle.exportKey("jwk", rsaPublic);
console.log("rsa public jwk keys", Object.keys(rsaPublicJwk).sort().join(","));
const rsaFromJwk = await subtle.importKey("jwk", rsaPrivateJwk, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["sign"]);
console.log("rsa jwk round trip", hex(await subtle.sign({ name: "RSASSA-PKCS1-v1_5" }, rsaFromJwk, rsaMessage)));
const rsaPublicFromJwk = await subtle.importKey("jwk", rsaPublicJwk, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["verify"]);
console.log("rsa public jwk round trip", await subtle.verify({ name: "RSASSA-PKCS1-v1_5" }, rsaPublicFromJwk, rsaSignature, rsaMessage));
await show("rsa export pkcs8 of public", () => subtle.exportKey("pkcs8", rsaPublic));
await show("rsa export spki of private", () => subtle.exportKey("spki", rsaPrivate));
await show("rsa export raw", () => subtle.exportKey("raw", rsaPrivate));
await show("rsa sign with public", () => subtle.sign("RSASSA-PKCS1-v1_5", rsaPublic, rsaMessage));
await show("rsa import spki sign usage", () => subtle.importKey("spki", spki, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["sign"]));
await show("rsa import raw format", () => subtle.importKey("raw", spki, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, true, ["verify"]));
await show("encrypt with hmac key", () => subtle.encrypt("HMAC", key, new Uint8Array(4)));

// ---------------------------------------------------------------------------------------
// Randomized keys and operations, checked only by round trip.

const randomAes = await subtle.generateKey({ name: "AES-GCM", length: 256 }, true, ["encrypt", "decrypt"]);
console.log("random aes", algorithm(randomAes));
const randomIv = globalThis.crypto.getRandomValues(new Uint8Array(12));
const randomText = globalThis.crypto.getRandomValues(new Uint8Array(37));
const randomCipher = await subtle.encrypt({ name: "AES-GCM", iv: randomIv }, randomAes, randomText);
const randomBack = new Uint8Array(await subtle.decrypt({ name: "AES-GCM", iv: randomIv }, randomAes, randomCipher));
console.log("random gcm round trip", randomBack.length === randomText.length && randomBack.every((byte, i) => byte === randomText[i]));
const randomCbc = await subtle.generateKey({ name: "AES-CBC", length: 128 }, true, ["encrypt", "decrypt"]);
const randomCbcIv = globalThis.crypto.getRandomValues(new Uint8Array(16));
const randomCbcCipher = await subtle.encrypt({ name: "AES-CBC", iv: randomCbcIv }, randomCbc, randomText);
const randomCbcBack = new Uint8Array(await subtle.decrypt({ name: "AES-CBC", iv: randomCbcIv }, randomCbc, randomCbcCipher));
console.log("random cbc round trip", randomCbcBack.length === randomText.length && randomCbcBack.every((byte, i) => byte === randomText[i]));

const rsaPair = await subtle.generateKey({ name: "RSASSA-PKCS1-v1_5", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" }, true, ["sign", "verify"]);
console.log("rsa pair", rsaPair.publicKey.type, rsaPair.privateKey.type, JSON.stringify(rsaPair.publicKey.usages), JSON.stringify(rsaPair.privateKey.usages), rsaAlgorithm(rsaPair.publicKey));
console.log("rsa round trip", await subtle.verify({ name: "RSASSA-PKCS1-v1_5" }, rsaPair.publicKey, await subtle.sign({ name: "RSASSA-PKCS1-v1_5" }, rsaPair.privateKey, randomText), randomText));
const pssPair = await subtle.generateKey({ name: "RSA-PSS", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-384" }, true, ["sign", "verify"]);
console.log("pss pair", rsaAlgorithm(pssPair.privateKey));
const pssSignature = await subtle.sign({ name: "RSA-PSS", saltLength: 32 }, pssPair.privateKey, randomText);
console.log("pss round trip", await subtle.verify({ name: "RSA-PSS", saltLength: 32 }, pssPair.publicKey, pssSignature, randomText));
const oaepPair = await subtle.generateKey({ name: "RSA-OAEP", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" }, true, ["encrypt", "decrypt"]);
console.log("oaep pair", rsaAlgorithm(oaepPair.publicKey));
const oaepCipher = await subtle.encrypt({ name: "RSA-OAEP" }, oaepPair.publicKey, randomText);
console.log("oaep round trip", Buffer.from(await subtle.decrypt({ name: "RSA-OAEP" }, oaepPair.privateKey, oaepCipher)).length === randomText.length);
const oaepLabel = new Uint8Array([1, 2, 3]);
const oaepLabelCipher = await subtle.encrypt({ name: "RSA-OAEP", label: oaepLabel }, oaepPair.publicKey, randomText);
console.log("oaep label round trip", Buffer.from(await subtle.decrypt({ name: "RSA-OAEP", label: oaepLabel }, oaepPair.privateKey, oaepLabelCipher)).length === randomText.length);
await show("oaep wrong label", () => subtle.decrypt({ name: "RSA-OAEP", label: new Uint8Array([9]) }, oaepPair.privateKey, oaepLabelCipher));
await show("rsa generate bad usage", () => subtle.generateKey({ name: "RSASSA-PKCS1-v1_5", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" }, true, ["encrypt"]));
await show("oaep generate no private usage", () => subtle.generateKey({ name: "RSA-OAEP", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" }, true, ["encrypt"]));
await show("pss missing saltLength", () => subtle.sign("RSA-PSS", pssPair.privateKey, randomText));
