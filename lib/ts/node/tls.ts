// node:tls — OpenSSL drives the record layer; node:net owns descriptor readiness.
// Using memory BIOs rather than taking over a descriptor also supports TLS inside an HTTPS proxy tunnel.
import { Buffer } from "node:buffer";
import type * as Fs from "node:fs";
import { Socket, Server as NetServer, _normalizeArgs, isIP } from "node:net";
import { blobInternal } from "internal:blob";
import { nextTick } from "internal:loop";
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";
import { validateInt32 } from "internal:validators";
import { type X509Certificate, x509FromNative, x509ToLegacyObject } from "internal:crypto/x509";
import * as natives from "internal:modules";
import { lazyModule } from "internal:pyutil";
import * as py from "py:builtins";
import { ArrayPrototypeFilter, ArrayPrototypeJoin, ArrayPrototypePush, MapPrototypeGet, MapPrototypeSet, ObjectFreeze, StringPrototypeSplit, StringPrototypeStartsWith } from "internal:primordials";

type Dynamic = any;
type Callback = (error?: Dynamic) => void;
const ssl: () => Dynamic = lazyModule("ssl");
const tempfile: () => Dynamic = lazyModule("tempfile");
const ipaddress: () => Dynamic = lazyModule("ipaddress");

function pem(value: Dynamic): string {
	if (typeof value === "string") return value;
	if (Array.isArray(value)) return value.map(pem).join("\n");
	const blob = blobInternal(value);
	if (blob !== undefined) {
		const chunks: Uint8Array[] = [];
		for (const { store, offset, length } of blob.parts) {
			const bytes = store.readSync(offset, length);
			if (bytes !== null) { chunks.push(bytes); continue; }
			const reference = store.reference;
			if (reference === undefined) throw invalidArgType("certificate", ["string", "BufferSource", "BunFile"], value);
			// `node:fs` loads only for a certificate in a `Bun.file`.
			const file = (natives.builtin("node:fs") as typeof Fs.default).readFileSync("path" in reference ? reference.path : reference.fd);
			chunks.push(file.subarray(offset, offset + length));
		}
		return Buffer.concat(chunks).toString("utf8");
	}
	const view = tlsBytes("certificate", value, "utf8");
	return Buffer.from(view.buffer, view.byteOffset, view.byteLength).toString("utf8");
}

function alpn(protocols: Dynamic): Buffer {
	if (typeof protocols === "string") return Buffer.from(protocols);
	if (!Array.isArray(protocols)) return Buffer.from(tlsBytes("ALPNProtocols", protocols, "utf8"));
	const chunks = [];
	for (const protocol of protocols) {
		const bytes = Buffer.from(protocol);
		if (bytes.length < 1 || bytes.length > 255) throw invalidArgValue("ALPNProtocols", protocol);
		chunks.push(Buffer.from([bytes.length]), bytes);
	}
	return Buffer.concat(chunks);
}

function withPemFile(text: string, use: (path: string) => void): void {
	// The Python ssl APIs need paths. NamedTemporaryFile uses mode 0600 and
	// unlinks the file on close, even if OpenSSL rejects the contents.
	const file = tempfile().NamedTemporaryFile();
	try {
		file.write(Buffer.from(text));
		file.flush();
		use(file.name);
	} finally { file.close(); }
}

export const DEFAULT_CIPHERS = "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA";
export const DEFAULT_MIN_VERSION = "TLSv1.2";
export const DEFAULT_MAX_VERSION = "TLSv1.3";
function protocol(version: string): number {
	switch (version) {
		case "TLSv1": return 0x301;
		case "TLSv1.1": return 0x302;
		case "TLSv1.2": return 0x303;
		case "TLSv1.3": return 0x304;
		default: throw codedError("ERR_TLS_INVALID_PROTOCOL_VERSION", `Unknown TLS protocol version ${version}`);
	}
}

// Hosts and SNI are per SSLObject; only the protocol and verification policy belong here.
// Bound the number of native CA stores retained by applications with varying policies.
const contexts = new Map<string, Dynamic>();

/** Prepare the OpenSSL context before a socket connects or a listener binds. */
export function createSecureContext(opts: Dynamic = {}, server = false): Dynamic {
	const { ca, cert, key, passphrase, ALPNProtocols, crl, dhParamsFile, secureOptions, lowMemoryMode } = opts;
	const requestCert = server && !!opts.requestCert;
	const reject = opts.rejectUnauthorized !== false;
	const min = protocol(opts.minVersion ?? DEFAULT_MIN_VERSION);
	const max = protocol(opts.maxVersion ?? DEFAULT_MAX_VERSION);
	const cipherList = opts.ciphers ?? DEFAULT_CIPHERS;
	// Snapshot caller-owned wire bytes: even a SharedArrayBuffer mutation must not
	// make the cached policy differ from the one installed in OpenSSL.
	const protocols = ALPNProtocols == null ? null : alpn(ALPNProtocols);
	let cacheKey: string | undefined;
	if (ca == null && cert == null && key == null && passphrase == null && crl == null &&
		dhParamsFile == null && secureOptions == null && !lowMemoryMode && typeof cipherList === "string") {
		cacheKey = !server && reject && min === 0x303 && max === 0x304 && cipherList === DEFAULT_CIPHERS && protocols === null
			? "" : JSON.stringify([server, requestCert, reject, min, max, cipherList === DEFAULT_CIPHERS ? null : cipherList, protocols?.toString("hex")]);
		const cached = MapPrototypeGet(contexts, cacheKey);
		if (cached !== undefined) return cached;
	}
	const lib = ssl();
	const ctx = lib.SSLContext(server ? lib.PROTOCOL_TLS_SERVER : lib.PROTOCOL_TLS_CLIENT);
	// Chain validation is OpenSSL's. Node checks the identity separately, only after the chain passed.
	py.setattr(ctx, "check_hostname", false);
	const mode = server ? (requestCert ? (reject ? lib.CERT_REQUIRED : lib.CERT_OPTIONAL) : lib.CERT_NONE)
		: reject ? lib.CERT_REQUIRED : lib.CERT_NONE;
	py.setattr(ctx, "verify_mode", mode);
	py.setattr(ctx, "minimum_version", min);
	py.setattr(ctx, "maximum_version", max);
	if (ca != null) {
		const roots = pem(ca);
		if (roots.length) ctx.load_verify_locations(null, null, roots);
	} else if (!server || requestCert) {
		ctx.set_default_verify_paths();
	}
	// On macOS the first read of `rootCertificates` makes (and caches) the default context.
	const ciphers = StringPrototypeSplit(cipherList, ":");
	const suites = ArrayPrototypeFilter(ciphers, (item: string) => StringPrototypeStartsWith(item, "TLS_"));
	const legacy = ArrayPrototypeFilter(ciphers, (item: string) => !StringPrototypeStartsWith(item, "TLS_"));
	if (suites.length) ctx.set_ciphersuites(ArrayPrototypeJoin(suites, ":"));
	if (legacy.length) ctx.set_ciphers(ArrayPrototypeJoin(legacy, ":"));
	else if (suites.length) py.setattr(ctx, "minimum_version", protocol("TLSv1.3"));
	else throw invalidArgValue("ciphers", cipherList);
	if (protocols !== null) ctx._set_alpn_protocols(protocols);
	if (secureOptions != null) {
		if (typeof secureOptions !== "number") throw invalidArgType("secureOptions", "number", secureOptions);
		if (!Number.isSafeInteger(secureOptions) || secureOptions < 0) throw invalidArgValue("secureOptions", secureOptions);
	}
	if (dhParamsFile != null) ctx.load_dh_params(dhParamsFile);
	if (crl != null) withPemFile(pem(crl), path => ctx.load_verify_locations(path));
	if (secureOptions != null || lowMemoryMode || crl != null) {
		ctx._x2_context_options(BigInt(secureOptions ?? 0), !!lowMemoryMode, crl != null);
	}
	if (cert != null || key != null) {
		const contents = `${cert == null ? "" : pem(cert)}\n${key == null ? "" : pem(key)}\n`;
		withPemFile(contents, path => ctx.load_cert_chain(path, null, passphrase ?? ""));
	}
	if (cacheKey !== undefined) {
		if (contexts.size >= 16) contexts.delete(contexts.keys().next().value);
		MapPrototypeSet(contexts, cacheKey, ctx);
	}
	return ctx;
}

let rootCertificateList: readonly string[] | undefined;
/** The PEM roots of the default trust store. Loading OpenSSL's store costs milliseconds, so it
 * is read on first use, as Node's and Bun's `rootCertificates` getter does. */
function loadRootCertificates(): readonly string[] {
	if (rootCertificateList !== undefined) return rootCertificateList;
	// Python may supplement OpenSSL defaults with Linux fallback paths or Windows stores.
	const lib = ssl();
	const rootsContext = process.platform === "linux" || process.platform === "win32" ? lib.create_default_context() : createSecureContext();
	const list: string[] = [];
	const certificates = rootsContext.get_ca_certs(true);
	for (let index = 0; index < certificates.length; index++) ArrayPrototypePush(list, lib.DER_cert_to_PEM_cert(certificates[index]));
	return rootCertificateList = ObjectFreeze(list);
}
export let rootCertificates: readonly string[];
natives.lazyExport(import.meta, "rootCertificates", loadRootCertificates);

const verifyCodes: Dynamic = {
	2: "UNABLE_TO_GET_ISSUER_CERT", 7: "CERT_SIGNATURE_FAILURE", 9: "CERT_NOT_YET_VALID", 10: "CERT_HAS_EXPIRED",
	18: "DEPTH_ZERO_SELF_SIGNED_CERT", 19: "SELF_SIGNED_CERT_IN_CHAIN", 20: "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
	21: "UNABLE_TO_VERIFY_LEAF_SIGNATURE", 23: "CERT_REVOKED", 26: "INVALID_PURPOSE", 27: "CERT_UNTRUSTED", 28: "CERT_REJECTED",
};
function verificationCode(code: number): string { return verifyCodes[code] ?? `X509_V_ERR_${code}`; }
function tlsError(error: Dynamic): Error {
	if (error instanceof ssl().SSLCertVerificationError) return codedError(verificationCode(error.verify_code), error.verify_message);
	if (error instanceof ssl().SSLError) return codedError(`ERR_SSL_${error.reason ?? "TLS"}`, py.str(error));
	return error;
}

function tlsBytes(name: string, value: unknown, encoding: string): Uint8Array {
	if (typeof value === "string") return Buffer.from(value, encoding);
	if (value instanceof Uint8Array) return value;
	if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
	if (value instanceof ArrayBuffer || value instanceof SharedArrayBuffer) return new Uint8Array(value);
	throw invalidArgType(name, ["string", "ArrayBuffer", "ArrayBufferView"], value);
}

function optionalBuffer(bytes: Dynamic): Buffer | undefined {
	return bytes == null ? undefined : Buffer.from(bytes);
}

function dnsMatch(host: string, pattern: string): boolean {
	if (/[^\x21-\x7e]/.test(pattern)) return false;
	const a = host.toLowerCase().replace(/\.$/, "").split(".");
	const b = pattern.toLowerCase().replace(/\.$/, "").split(".");
	if (!a[0] || a.length !== b.length) return false;
	for (let i = 1; i < a.length; i++) if (a[i] !== b[i]) return false;
	const parts = b[0].split("*");
	if (parts.length === 1) return a[0] === b[0];
	return b.length >= 3 && parts.length === 2 && !b[0].includes("xn--") && a[0].length >= parts[0].length + parts[1].length && a[0].startsWith(parts[0]) && a[0].endsWith(parts[1]);
}
export function checkServerIdentity(hostname: string, cert: Dynamic): Error | undefined {
	const ip = isIP(hostname);
	const host = ip ? py.str(ipaddress().ip_address(hostname)) : hostname;
	let hasDNS = false;
	// Consume a whole GeneralName, including JSON-quoted values. Never treat a comma
	// in e.g. a URI SAN as the start of an additional trusted DNS name.
	const san = cert.subjectaltname;
	if (san) {
		const field = /([^:,]+):("(?:[^"\\]|\\.)*"|[^",]*)(?:, |$)/gy;
		let offset = 0;
		let matches = false;
		while (offset < san.length) {
			field.lastIndex = offset;
			const m = field.exec(san);
			if (!m) throw codedError("ERR_TLS_CERT_ALTNAME_FORMAT", "Invalid subject alternative name string");
			offset += m[0].length;
			const name = m[2].startsWith('"') ? JSON.parse(m[2]) : m[2];
			if (m[1] === "DNS") { hasDNS = true; if (!ip && dnsMatch(host, name)) matches = true; }
			if (ip && m[1] === "IP Address" && isIP(name) && py.str(ipaddress().ip_address(name)) === host) matches = true;
		}
		if (matches) return;
	}
	const cn = cert.subject?.CN;
	if (!ip && !hasDNS && cn != null && (Array.isArray(cn) ? cn : [cn]).some(name => dnsMatch(host, name))) return;
	const reason = `Host: ${hostname} is not in the cert's altnames: ${san ?? cn ?? ""}`;
	const err: Dynamic = codedError("ERR_TLS_CERT_ALTNAME_INVALID", `Hostname/IP does not match certificate's altnames: ${reason}`);
	err.host = hostname; err.cert = cert; err.reason = reason;
	return err;
}

export class TLSSocket extends Socket {
	encrypted = true;
	authorized = false;
	authorizationError: string | null = null;
	alpnProtocol: string | false = false;
	secureConnecting = true;
	#raw: Dynamic;
	#engine: Dynamic;
	#input: Dynamic;
	#output: Dynamic;
	#options: Dynamic;
	#server: boolean;
	#requestCert: boolean;
	#rejectUnauthorized: boolean;
	#authorizationFailure: Error | null = null;
	#renegotiating = false;
	#blocked = false;
	#driving = false;
	#ended = false;
	#waiting: Callback | undefined;
	#received = 0;
	#sent = 0;

	constructor(socket: Dynamic, options: Dynamic = {}, ctx?: Dynamic) {
		super({ allowHalfOpen: options.allowHalfOpen, highWaterMark: options.highWaterMark, signal: options.signal });
		this.#options = options;
		this.#server = !!options.isServer;
		this.#requestCert = !!options.requestCert;
		this.#rejectUnauthorized = options.rejectUnauthorized !== false;
		this.#raw = socket ?? new Socket({ allowHalfOpen: true });
		this._parent = this.#raw;
		const lib = ssl();
		const sslContext = ctx ?? options.secureContext ?? createSecureContext(options, this.#server);
		this.#input = lib.MemoryBIO();
		this.#output = lib.MemoryBIO();
		this.#engine = sslContext.wrap_bio(this.#input, this.#output, this.#server, this.#server ? null : options.servername || null);
		if (this.#server && this.#requestCert && !this.#rejectUnauthorized) this.setVerifyMode(true, false);
		if (!this.#server && options.session != null) this.setSession(options.session);
		const raw = this.#raw;
		raw.on("error", (e: Error) => this.destroy(e));
		raw.on("timeout", () => this.emit("timeout"));
		raw.on("data", (chunk: Uint8Array) => this._feedInitialData(chunk));
		raw.on("end", () => {
			if (!this.destroyed && !this.#ended) { this.#input.write_eof(); this.#drive(); }
		});
		raw.on("close", () => {
			if (!this.destroyed && !this.#ended && !this.#blocked) this.destroy(codedError("ECONNRESET", "TLS socket disconnected"));
		});
		raw.on("connect", () => { this.connecting = false; this.emit("connect"); this.#drive(); });
		this.connecting = !!raw.connecting;
		if (socket && !raw.connecting) nextTick(() => this.#drive());
	}

	/** Replay record bytes already read by the transport during a TLS upgrade. */
	_feedInitialData(chunk: Uint8Array): void {
		if (this.destroyed) return;
		this.#input.write(chunk);
		this.#drive();
	}

	#flush(cb?: Callback): void {
		if (this.#output.pending) {
			const bytes = Buffer.from(this.#output.read());
			if (cb) this.#raw.write(bytes, cb); else this.#raw.write(bytes);
		} else if (cb) cb();
	}
	#drive(): void {
		if (this.#driving || this.destroyed || this.connecting || this.#ended) return;
		this.#driving = true;
		try {
			if (this.secureConnecting || this.#renegotiating) {
				const initialHandshake = this.secureConnecting;
				this.#engine.do_handshake();
				this.#flush();
				if (!this.#server || this.#requestCert) {
					let error: Dynamic;
					if (!this.#rejectUnauthorized) {
						const code = this.#engine._sslobj._x2_verify_result;
						if (code) error = codedError(verificationCode(code), "Certificate chain verification failed");
					}
					if (!error && !this.#server) {
						const name = this.getServername() || this.#options.host || this.#raw._host || "localhost";
						error = (this.#options.checkServerIdentity ?? checkServerIdentity)(name, this.getPeerCertificate());
					}
					if (!error && this.#server && !this.#engine.getpeercert(true)) error = codedError("UNABLE_TO_GET_ISSUER_CERT", "Peer did not return a certificate");
					this.#authorizationFailure = error ?? null;
					this.authorizationError = error?.code ?? null;
					this.authorized = !error;
					if (error && this.#rejectUnauthorized) { this.destroy(error); return; }
				}
				this.alpnProtocol = this.#engine.selected_alpn_protocol() || false;
				this.secureConnecting = false;
				this.#renegotiating = false;
				this.emit("secure");
				if (initialHandshake && !this.#server) this.emit("secureConnect");
				const waiting = this.#waiting;
				this.#waiting = undefined;
				if (waiting) waiting();
			}
			while (!this.#blocked && !this.destroyed) {
				const data = Buffer.from(this.#engine.read(16384));
				if (!data.length) { this.#ended = true; this.push(null); break; }
				this.#received += data.length;
				if (!this.push(data)) { this.#blocked = true; this.#raw.pause(); }
			}
		} catch (error) {
			if (!(error instanceof ssl().SSLWantReadError)) {
				const failure = tlsError(error);
				if (error instanceof ssl().SSLCertVerificationError) {
					this.#authorizationFailure = failure;
					this.authorizationError = error.verify_code === undefined ? null : verificationCode(error.verify_code);
				}
				this.#ended = true;
				// OpenSSL may queue a fatal alert before reporting the handshake error.
				this.#flush(() => this.destroy(failure));
			}
		} finally { this.#driving = false; if (!this.destroyed) this.#flush(); }
	}
	_read(): void {
		if (this.#blocked) { this.#blocked = false; this.#raw.resume(); this.#drive(); }
	}
	_write(data: Dynamic, enc: string, cb: Callback): void {
		if (this.secureConnecting || this.#renegotiating) { this.#waiting = err => err ? cb(err) : this._write(data, enc, cb); return; }
		try {
			const bytes = typeof data === "string" ? Buffer.from(data, enc) : data;
			if (bytes.length) this.#sent += this.#engine.write(bytes);
			this.#flush(cb);
		} catch (err) { cb(tlsError(err)); }
	}
	_writev(entries: Dynamic[], cb: Callback): void {
		this._write(Buffer.concat(entries.map(entry => typeof entry.chunk === "string" ? Buffer.from(entry.chunk, entry.encoding) : entry.chunk)), "buffer", cb);
	}
	_final(cb: Callback): void {
		if (this.secureConnecting || this.#renegotiating) { this.#waiting = err => err ? cb(err) : this._final(cb); return; }
		try { this.#engine.unwrap(); }
		catch (err) { if (!(err instanceof ssl().SSLWantReadError)) { cb(tlsError(err)); return; } }
		this.#flush(); this.#raw.end(cb);
	}
	_destroy(err: Dynamic, cb: Callback): void {
		this.#raw?.destroy();
		const waiting = this.#waiting;
		this.#waiting = undefined;
		if (waiting) waiting(err ?? codedError("ERR_STREAM_DESTROYED", "TLS socket destroyed"));
		super._destroy(err, cb);
	}
	connect(...args: Dynamic[]): this { this.connecting = true; this.#raw.connect(...args); return this; }
	setTimeout(ms: number, cb?: () => void): this { this.timeout = ms; this.#raw.setTimeout(ms); if (cb) this.once("timeout", cb); return this; }
	setNoDelay(enable?: boolean): this { this.#raw.setNoDelay(enable); return this; }
	setKeepAlive(enable?: boolean, delay?: number): this { this.#raw.setKeepAlive(enable, delay); return this; }
	ref(): this { this.#raw.ref(); return this; }
	unref(): this { this.#raw.unref(); return this; }
	address(): Dynamic { return this.#raw.address(); }
	get pending(): boolean { return this.connecting; }
	get localAddress(): Dynamic { return this.#raw.localAddress; }
	get localFamily(): Dynamic { return this.#raw.localFamily; }
	get localPort(): Dynamic { return this.#raw.localPort; }
	get remoteAddress(): Dynamic { return this.#raw.remoteAddress; }
	get remoteFamily(): Dynamic { return this.#raw.remoteFamily; }
	get remotePort(): Dynamic { return this.#raw.remotePort; }
	get bytesRead(): number { return this.#received; }
	get bytesWritten(): number { return this.#sent; }
	/** Negotiated protocol, or null until the handshake is complete. */
	getProtocol(): string | null { return this.destroyed ? null : this.#engine.version(); }

	/** Names and protocol of the negotiated TLS cipher suite. */
	getCipher(): { name: string; standardName: string; version: string } | null {
		const cipher = this.destroyed ? null : this.#engine._sslobj._x2_cipher();
		return cipher == null ? null : { name: cipher[0], standardName: cipher[1], version: cipher[2] };
	}

	/** The verification error, including its code, on a permitted untrusted connection. */
	getAuthorizationError(): Error | null { return this.#authorizationFailure; }

	/** The locally selected certificate in Node's legacy certificate format. */
	getCertificate(): Dynamic {
		if (this.destroyed) return null;
		return this.getX509Certificate()?.toLegacyObject() ?? {};
	}

	/** The peer certificate, optionally with the supplied issuer chain. */
	getPeerCertificate(detailed = false): Dynamic {
		if (this.destroyed) return null;
		const cert = this.#peerX509(detailed);
		return cert === undefined ? {} : x509ToLegacyObject(cert, detailed);
	}

	#peerX509(detailed: boolean): X509Certificate | undefined {
		if (this.destroyed) return undefined;
		const handle = this.#engine._sslobj;
		const cert = handle._x2_certificate(true);
		const chain = detailed && cert != null ? handle.get_unverified_chain() : null;
		return cert == null ? undefined : x509FromNative(cert, chain == null ? undefined : chain);
	}

	/** The peer X.509 certificate and its available issuer certificates. */
	getPeerX509Certificate(): X509Certificate | undefined { return this.#peerX509(true); }

	/** The X.509 certificate selected locally for this TLS connection. */
	getX509Certificate(): X509Certificate | undefined {
		const cert = this.destroyed ? null : this.#engine._sslobj._x2_certificate(false);
		return cert == null ? undefined : x509FromNative(cert);
	}

	/** The server name indicated on this TLS connection. */
	getServername(): string | null {
		return this.destroyed ? null : this.#engine._sslobj._x2_servername();
	}

	/** Sets the Server Name Indication for a client handshake. */
	setServername(name: string): void {
		if (typeof name !== "string") throw invalidArgType("servername", "string", name);
		if (this.#server) throw codedError("ERR_TLS_SNI_FROM_SERVER", "Cannot issue SNI from a TLS server-side socket");
		if (this.destroyed) return;
		try { this.#engine._sslobj._x2_set_servername(name); }
		catch (error) { throw tlsError(error); }
	}

	/** Exports bytes derived from the negotiated TLS session secrets. */
	exportKeyingMaterial(length: number, label: string, context?: unknown): Buffer {
		validateInt32(length, "length", 0);
		if (typeof label !== "string") throw invalidArgType("label", "string", label);
		if (this.secureConnecting || this.destroyed) throw codedError("ERR_TLS_INVALID_STATE", "TLS handshake is not complete");
		const handle = this.#engine._sslobj;
		try {
			return Buffer.from(context === undefined ? handle._x2_export_keying_material(length, label)
				: handle._x2_export_keying_material(length, label, tlsBytes("context", context, "utf8")));
		} catch (error) { throw tlsError(error); }
	}

	/** The most recent TLS Finished message sent over this connection. */
	getFinished(): Buffer | undefined {
		return this.destroyed ? undefined : optionalBuffer(this.#engine._sslobj._x2_finished(false));
	}

	/** The most recent TLS Finished message received from the peer. */
	getPeerFinished(): Buffer | undefined {
		return this.destroyed ? undefined : optionalBuffer(this.#engine._sslobj._x2_finished(true));
	}

	/** Information on the temporary key used during a client handshake. */
	getEphemeralKeyInfo(): { type?: string; size?: number; name?: string } | null {
		if (this.#server || this.destroyed) return null;
		const key = this.#engine._sslobj._x2_ephemeral_key_info();
		if (key == null) return {};
		return key[2] == null ? { type: key[0], size: key[1] } : { type: key[0], size: key[1], name: key[2] };
	}

	/** Signature algorithms shared with the peer, in negotiated preference order. */
	getSharedSigalgs(): string[] {
		return this.destroyed ? [] : Array.from(this.#engine._sslobj._x2_shared_sigalgs());
	}

	/** Serializes the TLS session so a new client can attempt resumption. */
	getSession(): Buffer | undefined {
		return this.destroyed ? undefined : optionalBuffer(this.#engine._sslobj._x2_session());
	}

	/** Offers a previously serialized session on the next client handshake. */
	setSession(session: unknown): void {
		const bytes = tlsBytes("session", session, "latin1");
		if (this.destroyed) return;
		try { this.#engine._sslobj._x2_set_session(bytes); }
		catch (error) { throw tlsError(error); }
	}

	/** The session ticket supplied to a client for TLS resumption, when available. */
	getTLSTicket(): Buffer | undefined {
		return this.destroyed ? undefined : optionalBuffer(this.#engine._sslobj._x2_ticket());
	}

	/** Whether the handshake resumed an existing TLS session. */
	isSessionReused(): boolean { return !this.destroyed && this.#engine.session_reused; }

	/** Limits the plaintext size of TLS records sent by this connection. */
	setMaxSendFragment(size: number): boolean {
		validateInt32(size, "size");
		return !this.destroyed && this.#engine._sslobj._x2_set_max_send_fragment(size);
	}

	/** Sets per-socket certificate policy without mutating a shared context. */
	setVerifyMode(requestCert: boolean, rejectUnauthorized: boolean): void {
		if (this.destroyed) return;
		this.#requestCert = !!requestCert;
		this.#rejectUnauthorized = !!rejectUnauthorized;
		this.#engine._sslobj._x2_set_verify_mode(this.#requestCert, this.#rejectUnauthorized);
	}

	/** Replaces this socket's certificate, key and chain without changing its context. */
	setKeyCert(options: Dynamic): void {
		if (this.destroyed) return;
		const context = options instanceof ssl().SSLContext ? options : createSecureContext(options, this.#server);
		try { this.#engine._sslobj._x2_set_key_cert(context); }
		catch (error) { throw tlsError(error); }
	}

	/** Forbids a peer from initiating TLS renegotiation. */
	disableRenegotiation(): void {
		if (!this.destroyed) this.#engine._sslobj._x2_disable_renegotiation();
	}

	/** Starts renegotiation on earlier TLS versions that support it. */
	renegotiate(options: { requestCert?: boolean; rejectUnauthorized?: boolean } = {}, callback?: Callback): boolean {
		if (this.destroyed || this.secureConnecting || this.#renegotiating) return false;
		try {
			this.#engine._sslobj._x2_renegotiate();
			this.setVerifyMode(options.requestCert ?? this.#requestCert, options.rejectUnauthorized ?? this.#rejectUnauthorized);
		} catch (error) {
			if (callback) nextTick(callback, tlsError(error));
			return false;
		}
		if (callback) this.once("secure", callback);
		this.#renegotiating = true;
		this.#drive();
		return true;
	}
}

export function connect(...args: Dynamic[]): TLSSocket {
	const [base, cb] = _normalizeArgs(args);
	const extra = typeof args[0] === "object" ? null : typeof args[1] === "object" ? args[1] : typeof args[2] === "object" ? args[2] : null;
	const options = { ...base, ...extra, isServer: false };
	const tls = new TLSSocket(options.socket, options);
	if (cb) tls.once("secureConnect", cb);
	if (!options.socket) tls.connect(options);
	if (options.timeout) tls.setTimeout(options.timeout);
	return tls;
}

export class Server extends NetServer {
	constructor(options: Dynamic, cb?: Dynamic) {
		if (typeof options === "function") { cb = options; options = {}; }
		const opts = { ...options, isServer: true };
		super({ ...opts, allowHalfOpen: true });
		const ctx = createSecureContext(opts, true);
		if (cb) this.on("secureConnection", cb);
		this.on("connection", (raw: Socket) => {
			const tls = new TLSSocket(raw, opts, ctx);
			const onError = (err: Error) => this.emit("tlsClientError", err, tls);
			tls.once("error", onError);
			tls.once("secure", () => { tls.off("error", onError); this.emit("secureConnection", tls); });
		});
	}
}
export function createServer(options?: Dynamic, cb?: Dynamic): Server { return new Server(options, cb); }

export default {
	connect, createServer, createSecureContext, checkServerIdentity, Server, TLSSocket, DEFAULT_CIPHERS, DEFAULT_MIN_VERSION, DEFAULT_MAX_VERSION,
	get rootCertificates() { return loadRootCertificates(); },
};
