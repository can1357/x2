// node:tls — OpenSSL drives the record layer; node:net owns descriptor readiness.
// Using memory BIOs rather than taking over a descriptor also supports TLS inside an HTTPS proxy tunnel.
import { Buffer } from "node:buffer";
import { Socket, Server as NetServer, _normalizeArgs, isIP } from "node:net";
import { nextTick } from "internal:loop";
import { codedError, invalidArgValue } from "internal:errors";
import { lazyModule } from "internal:pyutil";
import * as py from "py:builtins";

type Dynamic = any;
type Callback = (error?: Dynamic) => void;
const ssl: () => Dynamic = lazyModule("ssl");
const tempfile: () => Dynamic = lazyModule("tempfile");
const ipaddress: () => Dynamic = lazyModule("ipaddress");

function pem(value: Dynamic): string {
	if (Array.isArray(value)) return value.map(pem).join("\n");
	return typeof value === "string" ? value : Buffer.from(value).toString("utf8");
}

function alpn(protocols: Dynamic): Uint8Array {
	if (!Array.isArray(protocols)) return protocols;
	const chunks = [];
	for (const protocol of protocols) {
		const bytes = Buffer.from(protocol);
		if (bytes.length < 1 || bytes.length > 255) throw invalidArgValue("ALPNProtocols", protocol);
		chunks.push(Buffer.from([bytes.length]), bytes);
	}
	return Buffer.concat(chunks);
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
function context(opts: Dynamic, server: boolean): Dynamic {
	const { ca, cert, key, passphrase, ALPNProtocols } = opts;
	const requestCert = server && !!opts.requestCert;
	const reject = opts.rejectUnauthorized !== false;
	const min = protocol(opts.minVersion ?? DEFAULT_MIN_VERSION);
	const max = protocol(opts.maxVersion ?? DEFAULT_MAX_VERSION);
	const cipherList = opts.ciphers ?? DEFAULT_CIPHERS;
	// Snapshot caller-owned wire bytes: even a SharedArrayBuffer mutation must not
	// make the cached policy differ from the one installed in OpenSSL.
	const protocols = ALPNProtocols instanceof Uint8Array ? Buffer.from(ALPNProtocols) : ALPNProtocols ? alpn(ALPNProtocols) : null;
	let cacheKey: string | undefined;
	if (ca == null && cert == null && key == null && passphrase == null && typeof cipherList === "string" &&
		(protocols === null || protocols instanceof Uint8Array)) {
		cacheKey = !server && reject && min === 0x303 && max === 0x304 && cipherList === DEFAULT_CIPHERS && protocols === null
			? "" : JSON.stringify([server, requestCert, reject, min, max, cipherList === DEFAULT_CIPHERS ? null : cipherList, protocols?.toString("hex")]);
		const cached = contexts.get(cacheKey);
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
	const ciphers = cipherList.split(":");
	const suites = ciphers.filter(item => item.startsWith("TLS_"));
	const legacy = ciphers.filter(item => !item.startsWith("TLS_"));
	if (suites.length) ctx.set_ciphersuites(suites.join(":"));
	if (legacy.length) ctx.set_ciphers(legacy.join(":"));
	else if (suites.length) py.setattr(ctx, "minimum_version", protocol("TLSv1.3"));
	else throw invalidArgValue("ciphers", cipherList);
	if (protocols !== null) ctx._set_alpn_protocols(protocols);
	if (cert != null || key != null) {
		// load_cert_chain requires paths. NamedTemporaryFile creates a private 0600 file
		// atomically and unlinks it on close, including on parse/password errors.
		const file = tempfile().NamedTemporaryFile();
		try {
			if (cert != null) file.write(Buffer.from(pem(cert) + "\n"));
			if (key != null) file.write(Buffer.from(pem(key) + "\n"));
			file.flush();
			ctx.load_cert_chain(file.name, null, passphrase ?? "");
		} finally { file.close(); }
	}
	if (cacheKey !== undefined) {
		if (contexts.size >= 16) contexts.delete(contexts.keys().next().value);
		contexts.set(cacheKey, ctx);
	}
	return ctx;
}

// Python may supplement OpenSSL defaults with Linux fallback paths or Windows stores.
const lib = ssl();
const rootsContext = process.platform === "linux" || process.platform === "win32" ? lib.create_default_context() : context({}, false);
export const rootCertificates = Object.freeze(Array.from(rootsContext.get_ca_certs(true), cert => lib.DER_cert_to_PEM_cert(cert)));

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

const nameLabels: Dynamic = { commonName: "CN", countryName: "C", stateOrProvinceName: "ST", localityName: "L", organizationName: "O", organizationalUnitName: "OU" };
function nameFields(entries: Dynamic): Dynamic {
	const obj = Object.create(null);
	for (const group of entries) for (const pair of group) {
		const name = nameLabels[pair[0]] ?? pair[0];
		if (obj[name] === undefined) obj[name] = pair[1];
		else if (Array.isArray(obj[name])) obj[name].push(pair[1]);
		else obj[name] = [obj[name], pair[1]];
	}
	return obj;
}
function peerCertificate(handle: Dynamic): Dynamic {
	const certs = handle._sslobj.get_unverified_chain();
	if (!certs || !py.len(certs)) return {};
	const leaf = certs[0];
	const info = leaf.get_info();
	const result: Dynamic = { subject: nameFields(info.subject), issuer: nameFields(info.issuer),
		valid_from: info.notBefore, valid_to: info.notAfter, serialNumber: info.serialNumber, raw: Buffer.from(leaf.public_bytes(2)) };
	const names = info.subjectAltName;
	if (names) {
		const fields = [];
		for (const pair of names) {
			const value = pair[1];
			fields.push(`${pair[0]}:${/[,"\\\x00-\x1f\x7f]/.test(value) ? JSON.stringify(value) : value}`);
		}
		result.subjectaltname = fields.join(", ");
	}
	return result;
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
		this.#raw = socket ?? new Socket({ allowHalfOpen: true });
		this._parent = this.#raw;
		const lib = ssl();
		const sslContext = ctx ?? context(options, this.#server);
		this.#input = lib.MemoryBIO();
		this.#output = lib.MemoryBIO();
		this.#engine = sslContext.wrap_bio(this.#input, this.#output, this.#server, this.#server ? null : options.servername || null);
		const raw = this.#raw;
		raw.on("error", (e: Error) => this.destroy(e));
		raw.on("timeout", () => this.emit("timeout"));
		raw.on("data", (chunk: Uint8Array) => {
			if (this.destroyed) return;
			this.#input.write(chunk);
			this.#drive();
		});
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
			if (this.secureConnecting) {
				this.#engine.do_handshake();
				this.#flush();
				if (!this.#server || this.#options.requestCert) {
					let error: Dynamic;
					if (this.#options.rejectUnauthorized === false) {
						const code = this.#engine._sslobj._x2_verify_result;
						if (code) error = codedError(verificationCode(code), "Certificate chain verification failed");
					}
					if (!error && !this.#server) {
						const name = this.#options.servername || this.#options.host || this.#raw._host || "localhost";
						error = (this.#options.checkServerIdentity ?? checkServerIdentity)(name, this.getPeerCertificate());
					}
					if (!error && this.#server && !this.#engine.getpeercert(true)) error = codedError("UNABLE_TO_GET_ISSUER_CERT", "Peer did not return a certificate");
					if (error && this.#options.rejectUnauthorized !== false) { this.destroy(error); return; }
					this.authorizationError = error?.code ?? null;
					this.authorized = !error;
				}
				this.alpnProtocol = this.#engine.selected_alpn_protocol() || false;
				this.secureConnecting = false;
				this.emit("secure");
				if (!this.#server) this.emit("secureConnect");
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
			if (!(error instanceof ssl().SSLWantReadError)) this.destroy(tlsError(error));
		} finally { this.#driving = false; if (!this.destroyed) this.#flush(); }
	}
	_read(): void {
		if (this.#blocked) { this.#blocked = false; this.#raw.resume(); this.#drive(); }
	}
	_write(data: Dynamic, enc: string, cb: Callback): void {
		if (this.secureConnecting) { this.#waiting = err => err ? cb(err) : this._write(data, enc, cb); return; }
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
		if (this.secureConnecting) { this.#waiting = err => err ? cb(err) : this._final(cb); return; }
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
	getProtocol(): string | null { return this.#engine.version(); }
	getCipher(): Dynamic { const c = this.#engine.cipher(); return c ? { name: c[0], version: c[1] } : null; }
	getPeerCertificate(): Dynamic { return this.secureConnecting && !this.#engine.version() ? {} : peerCertificate(this.#engine); }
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
		const ctx = context(opts, true);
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

export default { connect, createServer, checkServerIdentity, Server, TLSSocket, DEFAULT_CIPHERS, DEFAULT_MIN_VERSION, DEFAULT_MAX_VERSION, rootCertificates };
