import { Buffer } from "node:buffer";
import type { ServerOptions, TLSOptions } from "internal:bun/sql-options";
import type { CryptoKey } from "internal:crypto/subtle";
import { readFile } from "node:fs/promises";
import { invalidArgType, invalidArgValue } from "internal:errors";
import { EMPTY, Packet, Wire, lengthBytes, mysqlError, serverError, writeLength } from "internal:bun/sql-mysql-wire";

const LONG_PASSWORD = 1, FOUND_ROWS = 2, LONG_FLAG = 4, CONNECT_WITH_DB = 8;
const PROTOCOL_41 = 1 << 9, SSL = 1 << 11, TRANSACTIONS = 1 << 13, SECURE_CONNECTION = 1 << 15;
const MULTI_STATEMENTS = 1 << 16, MULTI_RESULTS = 1 << 17, PS_MULTI_RESULTS = 1 << 18;
const PLUGIN_AUTH = 1 << 19, CONNECT_ATTRS = 1 << 20, LENENC_AUTH = 1 << 21, DEPRECATE_EOF = 1 << 24;
const MARIADB_EXTENDED_TYPE_INFO = 1 << 3;
const DEFAULT_CAPS = LONG_PASSWORD | LONG_FLAG | PROTOCOL_41 | TRANSACTIONS | SECURE_CONNECTION |
	MULTI_STATEMENTS | MULTI_RESULTS | PS_MULTI_RESULTS | PLUGIN_AUTH | CONNECT_ATTRS | LENENC_AUTH | DEPRECATE_EOF;
const NATIVE = "mysql_native_password", CACHING = "caching_sha2_password", SHA256 = "sha256_password";
const ZERO = Buffer.alloc(1);

export type Negotiated = { deprecatedEOF: boolean; extendedTypes: boolean };

function greeting(packet: Buffer) {
	if (packet[0] === 0xff) throw serverError(packet);
	const input = new Packet(packet);
	if (input.u8() !== 10) throw mysqlError("UNSUPPORTED_PROTOCOL_VERSION", "Unsupported MySQL protocol version");
	input.z(); // server version
	input.skip(4); // connection ID
	const challengeHead = input.take(8);
	input.skip(1);
	const low = input.u16();
	input.skip(3); // default character set and server status
	const caps = low | (input.u16() << 16);
	const challengeLength = Math.max(21, input.u8());
	input.skip(6);
	const extendedTypes = !(caps & LONG_PASSWORD) && !!(input.u32() & MARIADB_EXTENDED_TYPE_INFO);
	if (caps & LONG_PASSWORD) input.skip(4);
	if (!(caps & PROTOCOL_41) || !(caps & SECURE_CONNECTION)) {
		throw mysqlError("UNSUPPORTED_PROTOCOL_VERSION", "MySQL server does not support Protocol 4.1 authentication");
	}
	const tail = input.take(challengeLength - 8);
	const plugin = caps & PLUGIN_AUTH ? input.z().toString() || NATIVE : NATIVE;
	return { caps, extendedTypes, nonce: Buffer.concat([challengeHead, tail.subarray(0, 12)]), plugin };
}

function attributes(query: string): Buffer {
	const pairs = ["_client_name", "Bun", "_client_version", process.versions.bun || process.version];
	if (query) pairs.push(...query.slice(0, -1).split("\0"));
	const entries = pairs.map(value => Buffer.from(value));
	let size = 0;
	for (const entry of entries) size += lengthBytes(entry.length) + entry.length;
	const out = Buffer.allocUnsafe(lengthBytes(size) + size);
	let offset = writeLength(out, size, 0);
	for (const entry of entries) {
		offset = writeLength(out, entry.length, offset);
		offset += entry.copy(out, offset);
	}
	return out;
}

function fullAuthentication(password: Buffer, plugin: string, encrypted: boolean, options: ServerOptions) {
	if (!password.length) return { bytes: ZERO, key: false };
	if (encrypted || (plugin === CACHING && options.path)) return { bytes: Buffer.concat([password, ZERO]), key: false };
	if (!options.allowPublicKeyRetrieval) {
		throw mysqlError("PUBLIC_KEY_RETRIEVAL_NOT_ALLOWED", "MySQL server public key retrieval is disabled. Connect with TLS or set allowPublicKeyRetrieval: true on a trusted network.");
	}
	return { bytes: Buffer.of(plugin === SHA256 ? 1 : 2), key: true };
}

async function firstAuthentication(password: Buffer, nonce: Buffer, plugin: string, encrypted: boolean, options: ServerOptions) {
	if (plugin !== NATIVE && plugin !== CACHING && plugin !== SHA256) {
		throw mysqlError("UNSUPPORTED_AUTH_PLUGIN", `Unsupported MySQL authentication plugin: ${plugin}`);
	}
	if (nonce.length !== 20) throw mysqlError("MISSING_AUTH_DATA", "Missing MySQL authentication challenge");
	if (plugin === SHA256) return fullAuthentication(password, plugin, encrypted, options);
	if (!password.length) return { bytes: EMPTY, key: false };
	// Auth crypto is loaded only for a password mechanism that uses it.
	const { createHash } = await import("internal:crypto/hash");
	const algorithm = plugin === NATIVE ? "sha1" : "sha256";
	const first = createHash(algorithm).update(password).digest() as Buffer;
	const second = createHash(algorithm).update(first).digest() as Buffer;
	const hash = createHash(algorithm);
	const third = (plugin === NATIVE ? hash.update(nonce).update(second) : hash.update(second).update(nonce)).digest() as Buffer;
	for (let i = 0; i < first.length; i++) first[i] ^= third[i];
	return { bytes: first, key: false };
}

async function encryptPassword(packet: Buffer, password: Buffer, nonce: Buffer): Promise<Buffer> {
	if (packet[0] !== 1) throw mysqlError("UNEXPECTED_PACKET", "Expected MySQL server public key");
	const pem = /^-----BEGIN PUBLIC KEY-----\s+([A-Za-z\d+/=\s]+)-----END PUBLIC KEY-----\s*\0?$/u.exec(packet.subarray(1).toString());
	if (!pem) throw mysqlError("INVALID_PUBLIC_KEY", "Invalid MySQL server RSA public key");
	// RSA needs a platform libcrypto; native-password and TLS logins do not.
	const { subtle } = await import("internal:crypto/subtle");
	let key: CryptoKey;
	try {
		key = await subtle.importKey("spki", Buffer.from(pem[1], "base64"), { name: "RSA-OAEP", hash: "SHA-1" }, false, ["encrypt"]);
	} catch { throw mysqlError("INVALID_PUBLIC_KEY", "Invalid MySQL server RSA public key"); }
	const scrambled = Buffer.allocUnsafe(password.length + 1);
	for (let i = 0; i < password.length; i++) scrambled[i] = password[i] ^ nonce[i % nonce.length];
	scrambled[password.length] = nonce[password.length % nonce.length];
	try { return Buffer.from(await subtle.encrypt("RSA-OAEP", key, scrambled)); }
	catch { throw mysqlError("FAILED_TO_ENCRYPT_PASSWORD", "Could not encrypt the MySQL password"); }
	finally { scrambled.fill(0); }
}

async function tlsMaterial(value: unknown, path: string | undefined): Promise<unknown> {
	if (value instanceof Blob) return Buffer.from(await value.arrayBuffer());
	if (Array.isArray(value)) return Promise.all(value.map(item => tlsMaterial(item, undefined)));
	if (value !== undefined || path === undefined) return value;
	return readFile(path);
}

async function upgradeTLS(wire: Wire, header: Buffer, options: ServerOptions, tls: TLSOptions): Promise<void> {
	// node:tls eagerly builds the system root store, so plain SQL must not load it.
	const [{ connect }, ca, cert, key] = await Promise.all([
		import("node:tls"), tlsMaterial(tls.ca, tls.caFile), tlsMaterial(tls.cert, tls.certFile), tlsMaterial(tls.key, tls.keyFile),
	]);
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	wire.send(header);
	wire.upgrade(socket => {
		const wrapped = connect({
			socket, ca, cert, key, passphrase: tls.passphrase, servername: tls.serverName || options.hostname,
			rejectUnauthorized: options.sslMode >= 3,
			checkServerIdentity: options.sslMode === 3 ? () => undefined : tls.checkServerIdentity,
		});
		wrapped.once("secureConnect", resolve);
		wrapped.once("error", reject);
		wrapped.once("close", () => reject(wire.failure));
		return wrapped;
	});
	try { await promise; }
	catch (error) {
		if (wire.failure?.code === "ERR_MYSQL_CONNECTION_TIMEOUT") throw wire.failure;
		throw mysqlError("AUTHENTICATION_FAILED", `MySQL TLS handshake failed: ${error instanceof Error ? error.message : String(error)}`);
	}
}

export async function authenticate(wire: Wire, passwordString: string, options: ServerOptions): Promise<Negotiated> {
	if (typeof passwordString !== "string") throw invalidArgType("password", "string", passwordString);
	if (passwordString.includes("\0")) throw invalidArgValue("password", "[REDACTED]", "must not contain null bytes");
	for (const [name, value] of [["username", options.username], ["database", options.database]]) {
		if (value.includes("\0")) throw invalidArgValue(name, value, "must not contain null bytes");
	}
	const password = Buffer.from(passwordString);
	try {
		const hello = greeting(await wire.read());
		let { nonce, plugin } = hello;
		const encrypted = options.sslMode > 0 && !!(hello.caps & SSL);
		if (!encrypted && options.sslMode >= 2) throw mysqlError("AUTHENTICATION_FAILED", "MySQL server does not support required TLS");
		const caps = (DEFAULT_CAPS | (options.foundRows ? FOUND_ROWS : 0) | (options.database ? CONNECT_WITH_DB : 0) |
			(encrypted ? SSL : 0)) & hello.caps;
		const header = Buffer.alloc(32);
		header.writeUInt32LE(caps >>> 0);
		header[8] = 45; // utf8mb4_general_ci
		if (hello.extendedTypes) header.writeUInt32LE(MARIADB_EXTENDED_TYPE_INFO, 28);
		if (encrypted) await upgradeTLS(wire, header, options, options.tls ?? {});
		let auth = await firstAuthentication(password, nonce, plugin, encrypted, options);
		const authLength = Buffer.allocUnsafe(caps & LENENC_AUTH ? lengthBytes(auth.bytes.length) : 1);
		if (caps & LENENC_AUTH) writeLength(authLength, auth.bytes.length, 0);
		else if (auth.bytes.length <= 255) authLength[0] = auth.bytes.length;
		else throw mysqlError("AUTHENTICATION_FAILED", "MySQL authentication response is too large");
		const response = [header, Buffer.from(options.username + "\0"), authLength, auth.bytes];
		if (caps & CONNECT_WITH_DB) response.push(Buffer.from(options.database + "\0"));
		if (caps & PLUGIN_AUTH) response.push(Buffer.from(plugin + "\0"));
		if (caps & CONNECT_ATTRS) response.push(attributes(options.query));
		wire.send(Buffer.concat(response));
		let switched = false;
		let moreData = plugin === CACHING;
		for (;;) {
			const packet = await wire.read();
			if (packet[0] === 0xff) throw serverError(packet);
			if (auth.key) {
				wire.send(await encryptPassword(packet, password, nonce));
				auth = { bytes: EMPTY, key: false };
				moreData = false;
			} else if (packet[0] === 0x00) {
				if (packet.length < 7) throw mysqlError("INVALID_OK_PACKET", "Invalid MySQL authentication response");
				wire.finish();
				return { deprecatedEOF: !!(caps & DEPRECATE_EOF), extendedTypes: hello.extendedTypes };
			} else if (packet[0] === 0xfe && !switched) {
				const input = new Packet(packet);
				input.skip(1);
				plugin = input.z().toString();
				nonce = input.rest();
				if (nonce.length === 21 && nonce[20] === 0) nonce = nonce.subarray(0, 20);
				auth = await firstAuthentication(password, nonce, plugin, encrypted, options);
				wire.send(auth.bytes);
				switched = true;
				moreData = plugin === CACHING;
			} else if (moreData && packet[0] === 1 && packet.length === 2 && (packet[1] === 3 || packet[1] === 4)) {
				moreData = false;
				switched = true;
				if (packet[1] === 4) {
					auth = fullAuthentication(password, plugin, encrypted, options);
					wire.send(auth.bytes);
				}
			} else {
				throw mysqlError("UNEXPECTED_PACKET", "Unexpected MySQL authentication packet");
			}
		}
	} finally { password.fill(0); }
}
