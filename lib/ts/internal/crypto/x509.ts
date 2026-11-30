// X509 and its keys keep owned OpenSSL handles; their JS views only translate
// representations that differ from the Python SSL API.
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";
import { lazyModule } from "internal:pyutil";
import { kValidateObjectAllowObjects, validateObject, validateOneOf, validateString } from "internal:validators";
import { getArrayBufferOrView, isAnyArrayBuffer, isArrayBufferView } from "internal:crypto/util";
import { ObjectDefineProperty, ObjectGetOwnPropertyNames } from "internal:primordials";

type Pair = [string, string];
type Validity = [string, [number, number, number, number, number, number] | null];
type KeyInfo = [string | null, number, string | null, string | null];
type NativeKey = object;

interface NativeCertificate {
	public_bytes(format: 1): string;
	public_bytes(format: 2): Uint8Array;
	_name(issuer: boolean, legacy: false): string | null;
	_name(issuer: boolean, legacy: true): Iterable<Pair>;
	_alt_names(access: boolean): Iterable<Pair> | null;
	_validity(end: boolean): Validity;
	_serial_number(): string;
	_fingerprint(algorithm: number): string;
	_signature_algorithm(numeric: boolean): string | null;
	_key_usage(): Iterable<string> | null;
	_is_ca(): boolean;
	_check_name(kind: number, name: string, flags: number): string | false | null;
	_check_issued(issuer: NativeCertificate): boolean;
	_same(other: NativeCertificate): boolean;
	_public_key(): NativeKey;
	_key_point(): Uint8Array;
	_verify_key(key: NativeKey, privateKey: boolean): boolean;
}

interface NativeSSL {
	Certificate: {
		_from_bytes(bytes: Uint8Array): NativeCertificate;
		_load_key(bytes: Uint8Array, privateKey: boolean, pem: boolean, type: string, passphrase: Uint8Array): NativeKey;
		_public_from_key(key: NativeKey): NativeKey;
		_key_bytes(key: NativeKey, privateKey: boolean, pem: boolean, type: string, cipher: string | null, passphrase: Uint8Array): string | Uint8Array;
		_key_info(key: NativeKey): KeyInfo;
		_keys_equal(left: NativeKey, right: NativeKey): boolean;
	};
	SSLError: new () => Error;
}

const ssl: () => NativeSSL = lazyModule("_ssl");
const kNative = Symbol("native certificate or key");
const noPassphrase = new Uint8Array(0);

function openssl<T>(operation: () => T, code: string, message: string): T {
	try {
		return operation();
	} catch (error) {
		if (!(error instanceof ssl().SSLError)) throw error;
		throw codedError(code, message);
	}
}

interface KeyOptions {
	format?: "pem" | "der";
	type?: "spki" | "pkcs1" | "pkcs8" | "sec1";
	cipher?: string;
	passphrase?: string | ArrayBuffer | ArrayBufferView;
}

let keyHandle: (key: KeyObject) => NativeKey;
let keyInfo: (key: KeyObject) => KeyInfo;

export class KeyObject {
	#native: NativeKey;
	#type: "public" | "private";
	#info?: KeyInfo;

	constructor(token: symbol, native: NativeKey, type: "public" | "private") {
		if (token !== kNative) throw codedError("ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor", TypeError);
		this.#native = native;
		this.#type = type;
	}

	static {
		keyHandle = key => key.#native;
		keyInfo = key => key.#info ??= ssl().Certificate._key_info(key.#native);
	}

	get type(): "public" | "private" { return this.#type; }
	get asymmetricKeyType(): string | undefined { return keyInfo(this)[0] ?? undefined; }
	get asymmetricKeyDetails(): Record<string, number | bigint | string | undefined> {
		const [kind, bits, first, second] = keyInfo(this);
		if (kind === "rsa" || kind === "rsa-pss") return { modulusLength: bits, publicExponent: BigInt(`0x${second}`) };
		if (kind === "ec") return { namedCurve: first ?? undefined };
		return {};
	}

	export(options: KeyOptions): Buffer | string {
		validateObject(options, "options");
		const { format, type, cipher, passphrase } = options;
		validateOneOf(format, "options.format", ["pem", "der"]);
		const privateKey = this.#type === "private";
		validateOneOf(type, "options.type", privateKey ? ["pkcs1", "pkcs8", "sec1"] : ["pkcs1", "spki"]);
		if ((type === "pkcs1" && this.asymmetricKeyType !== "rsa") || (type === "sec1" && this.asymmetricKeyType !== "ec")) {
			throw invalidArgValue("options.type", type, "is incompatible with the key type");
		}
		if (cipher !== undefined) {
			validateString(cipher, "options.cipher");
			if (!privateKey || (format === "der" && type !== "pkcs8")) throw invalidArgValue("options.cipher", cipher, "is not supported for this encoding");
			if (passphrase === undefined) throw invalidArgType("options.passphrase", ["string", "Buffer", "TypedArray", "DataView"], passphrase);
		}
		const password = passphrase === undefined ? noPassphrase : getArrayBufferOrView(passphrase, "options.passphrase");
		const value = openssl(() => ssl().Certificate._key_bytes(this.#native, privateKey, format === "pem", type!, cipher ?? null, password),
			"ERR_CRYPTO_OPERATION_FAILED", "Failed to encode key");
		return typeof value === "string" ? value : Buffer.from(value);
	}

	equals(other: unknown): boolean {
		if (!(other instanceof KeyObject)) throw invalidArgType("otherKeyObject", "KeyObject", other);
		return other.#type === this.#type && ssl().Certificate._keys_equal(this.#native, other.#native);
	}
}

function createKey(input: unknown, privateKey: boolean): KeyObject {
	if (input instanceof KeyObject) {
		if (privateKey || input.type !== "private") throw codedError("ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE", `Invalid key object type ${input.type}, expected private.`, TypeError);
		return new KeyObject(kNative, ssl().Certificate._public_from_key(keyHandle(input)), "public");
	}
	let key = input;
	let format = "pem";
	let type = "";
	let passphrase: unknown;
	if (typeof input !== "string" && !isAnyArrayBuffer(input) && !isArrayBufferView(input)) {
		validateObject(input, "key");
		const options = input as KeyOptions & { key: unknown };
		key = options.key;
		format = options.format ?? "pem";
		validateOneOf(format, "key.format", ["pem", "der"]);
		if (format === "der" || options.type !== undefined) {
			type = options.type!;
			validateOneOf(type, "key.type", privateKey ? ["pkcs1", "pkcs8", "sec1"] : ["pkcs1", "spki", "pkcs8", "sec1"]);
		}
		passphrase = options.passphrase;
	}
	const bytes = getArrayBufferOrView(key, "key");
	const password = passphrase === undefined ? noPassphrase : getArrayBufferOrView(passphrase, "key.passphrase");
	const readPrivate = privateKey || (format === "der" && (type === "pkcs8" || type === "sec1"));
	const native = openssl(() => ssl().Certificate._load_key(bytes, readPrivate, format === "pem", type, password),
		"ERR_OSSL_UNSUPPORTED", "Failed to decode key");
	return new KeyObject(kNative, readPrivate && !privateKey ? ssl().Certificate._public_from_key(native) : native,
		privateKey ? "private" : "public");
}

export function createPublicKey(key: unknown): KeyObject { return createKey(key, false); }
export function createPrivateKey(key: unknown): KeyObject { return createKey(key, true); }

interface CheckOptions {
	subject?: "default" | "always" | "never";
	wildcards?: boolean;
	partialWildcards?: boolean;
	multiLabelWildcards?: boolean;
	singleLabelSubdomains?: boolean;
}

function checkFlag(value: unknown, name: string, inverted: boolean, flag: number): number {
	if (value === undefined) return 0;
	if (typeof value !== "boolean") throw codedError("ERR_INVALID_ARG_TYPE", `${name} must be a boolean`, TypeError);
	return value !== inverted ? flag : 0;
}

function nameFlags(options: CheckOptions | undefined): number {
	if (options === undefined) return 0;
	validateObject(options, "options", kValidateObjectAllowObjects);
	const { subject, wildcards, partialWildcards, multiLabelWildcards, singleLabelSubdomains } = options;
	let flags = 0;
	if (subject === "always") flags |= 1;
	else if (subject === "never") flags |= 32;
	else if (subject !== undefined && subject !== "default") {
		if (typeof subject !== "string") throw invalidArgType("options.subject", "string", subject);
		throw codedError("ERR_INVALID_ARG_VALUE", "subject must be 'always' or 'never'", TypeError);
	}
	return flags | checkFlag(wildcards, "wildcards", true, 2) |
		checkFlag(partialWildcards, "partialWildcards", true, 4) |
		checkFlag(multiLabelWildcards, "multiLabelWildcards", false, 8) |
		checkFlag(singleLabelSubdomains, "singleLabelSubdomains", false, 16);
}

function dateOf(validity: Validity): Date {
	const parts = validity[1];
	if (parts == null) return new Date(NaN);
	const date = new Date(0);
	date.setUTCFullYear(parts[0], parts[1], parts[2]);
	date.setUTCHours(parts[3], parts[4], parts[5]);
	return date;
}

function nameObject(values: Iterable<Pair>): Record<string, string | string[]> {
	const result: Record<string, string | string[]> = Object.create(null);
	for (const [name, value] of values) {
		const previous = result[name];
		if (previous === undefined) result[name] = value;
		else if (Array.isArray(previous)) previous.push(value);
		else result[name] = [previous, value];
	}
	return result;
}

export interface LegacyCertificate {
	subject: Record<string, string | string[]>;
	issuer: Record<string, string | string[]>;
	subjectaltname?: string;
	infoAccess?: Record<string, string[]>;
	bits?: number;
	pubkey?: Buffer;
	modulus?: string;
	exponent?: string;
	asn1Curve?: string;
	nistCurve?: string;
	valid_from: string;
	valid_to: string;
	fingerprint: string;
	fingerprint256: string;
	fingerprint512: string;
	ext_key_usage?: string[];
	serialNumber: string;
	raw: Buffer;
	ca: boolean;
	issuerCertificate?: LegacyCertificate;
}

export class X509Certificate {
	#native: NativeCertificate;
	#chain: Iterable<NativeCertificate> | undefined;
	#nextIssuer: number;
	#issuerCertificate?: X509Certificate | null;
	#subject?: string | null;
	#issuer?: string | null;
	#san?: string | null;
	#access?: Pair[] | null;
	#accessString?: string;
	#start?: Validity;
	#end?: Validity;
	#startDate?: Date;
	#endDate?: Date;
	#fingerprint?: string;
	#fingerprint256?: string;
	#fingerprint512?: string;
	#keyUsage?: string[] | null;
	#serialNumber?: string;
	#ca?: boolean;
	#raw?: Buffer;
	#pem?: string;
	#publicKey?: KeyObject;

	constructor(buffer: unknown, token: symbol | undefined = undefined, chain?: Iterable<NativeCertificate>, nextIssuer = 0) {
		this.#chain = chain;
		this.#nextIssuer = nextIssuer;
		if (token === kNative) {
			this.#native = buffer as NativeCertificate;
			return;
		}
		if (arguments.length === 0) throw codedError("ERR_MISSING_ARGS", "X509Certificate constructor requires at least one argument", TypeError);
		if (typeof buffer !== "string" && !isAnyArrayBuffer(buffer) && !isArrayBufferView(buffer)) {
			throw codedError("ERR_INVALID_ARG_TYPE", "X509Certificate constructor argument must be a Buffer, TypedArray, or string", TypeError);
		}
		const bytes = getArrayBufferOrView(buffer, "buffer");
		this.#native = openssl(() => ssl().Certificate._from_bytes(bytes), "ERR_CRYPTO_INVALID_STATE", "Failed to parse X509 certificate");
	}

	get ca(): boolean { return this.#ca ??= this.#native._is_ca(); }
	get subject(): string | undefined {
		if (this.#subject === undefined) this.#subject = this.#native._name(false, false);
		return this.#subject ?? undefined;
	}
	get issuer(): string | undefined {
		if (this.#issuer === undefined) this.#issuer = this.#native._name(true, false);
		return this.#issuer ?? undefined;
	}
	get issuerCertificate(): X509Certificate | undefined {
		if (this.#issuerCertificate !== undefined) return this.#issuerCertificate ?? undefined;
		const source = this.#chain;
		if (source !== undefined) {
			const chain: NativeCertificate[] = Array.isArray(source) ? source : Array.from(source);
			this.#chain = undefined;
			for (let i = this.#nextIssuer; i < chain.length; ++i) {
				const candidate = chain[i];
				if (!this.#native._same(candidate) && this.#native._check_issued(candidate)) {
					return this.#issuerCertificate = new X509Certificate(candidate, kNative, chain, i + 1);
				}
			}
		}
		this.#issuerCertificate = null;
		return undefined;
	}
	get subjectAltName(): string | undefined {
		if (this.#san === undefined) {
			const names = this.#native._alt_names(false);
			this.#san = names == null ? null : Array.from(names, ([kind, value]) => `${kind}:${value}`).join(", ");
		}
		return this.#san ?? undefined;
	}
	#getAccess(): Pair[] | null {
		if (this.#access === undefined) {
			const access = this.#native._alt_names(true);
			this.#access = access == null ? null : Array.from(access);
		}
		return this.#access;
	}
	get infoAccess(): string | undefined {
		const access = this.#getAccess();
		return access == null ? undefined : this.#accessString ??= access.map(([kind, value]) => `${kind}:${value}\n`).join("");
	}
	get validFrom(): string { return (this.#start ??= this.#native._validity(false))[0]; }
	get validTo(): string { return (this.#end ??= this.#native._validity(true))[0]; }
	get validFromDate(): Date { return this.#startDate ??= dateOf(this.#start ??= this.#native._validity(false)); }
	get validToDate(): Date { return this.#endDate ??= dateOf(this.#end ??= this.#native._validity(true)); }
	get fingerprint(): string { return this.#fingerprint ??= this.#native._fingerprint(1); }
	get fingerprint256(): string { return this.#fingerprint256 ??= this.#native._fingerprint(256); }
	get fingerprint512(): string { return this.#fingerprint512 ??= this.#native._fingerprint(512); }
	get serialNumber(): string { return this.#serialNumber ??= this.#native._serial_number(); }
	get signatureAlgorithm(): string | undefined { return this.#native._signature_algorithm(false) ?? undefined; }
	get signatureAlgorithmOid(): string | undefined { return this.#native._signature_algorithm(true) ?? undefined; }
	get keyUsage(): string[] | undefined {
		if (this.#keyUsage === undefined) {
			const usage = this.#native._key_usage();
			this.#keyUsage = usage == null ? null : Array.from(usage);
		}
		return this.#keyUsage ?? undefined;
	}
	get raw(): Buffer { return this.#raw ??= Buffer.from(this.#native.public_bytes(2)); }
	get publicKey(): KeyObject {
		return this.#publicKey ??= new KeyObject(kNative,
			openssl(() => this.#native._public_key(), "ERR_OSSL_X509_PUBLIC_KEY_DECODE_ERROR", "Failed to decode certificate public key"), "public");
	}

	#checkName(kind: number, value: string, flags: number, error: string): string | undefined {
		const result = this.#native._check_name(kind, value, flags);
		if (result === false) throw codedError("ERR_INVALID_ARG_VALUE", error, TypeError);
		return result ?? undefined;
	}
	checkHost(name: string, options?: CheckOptions): string | undefined {
		validateString(name, "name");
		return this.#checkName(0, name, nameFlags(options), "Invalid name");
	}
	checkEmail(email: string, options?: Pick<CheckOptions, "subject">): string | undefined {
		validateString(email, "email");
		return this.#checkName(1, email, nameFlags(options), "Invalid email");
	}
	checkIP(ip: string): string | undefined {
		validateString(ip, "ip");
		return this.#checkName(2, ip, 0, "Invalid IP address");
	}
	checkIssued(otherCert: X509Certificate): boolean {
		if (!(otherCert instanceof X509Certificate)) throw codedError("ERR_INVALID_ARG_TYPE", "issuer must be a JSX509Certificate", TypeError);
		return this.#native._check_issued(otherCert.#native);
	}
	checkPrivateKey(key: KeyObject): boolean {
		if (!(key instanceof KeyObject)) throw invalidArgType("pkey", "KeyObject", key);
		if (key.type !== "private") throw invalidArgValue("pkey", key);
		return this.#native._verify_key(keyHandle(key), true);
	}
	verify(key: KeyObject): boolean {
		if (!(key instanceof KeyObject)) throw invalidArgType("pkey", "KeyObject", key);
		if (key.type !== "public") throw invalidArgValue("pkey", key);
		return this.#native._verify_key(keyHandle(key), false);
	}

	toString(): string { return this.#pem ??= this.#native.public_bytes(1); }
	toJSON(): string { return this.toString(); }
	toLegacyObject(): LegacyCertificate {
		let infoAccess: Record<string, string[]> | undefined;
		const access = this.#getAccess();
		if (access != null) {
			infoAccess = Object.create(null) as Record<string, string[]>;
			for (const [kind, value] of access) (infoAccess[kind] ??= []).push(value.startsWith('"') ? JSON.parse(value) : value);
		}
		const names = {
			subject: nameObject(this.#native._name(false, true)), issuer: nameObject(this.#native._name(true, true)),
			subjectaltname: this.subjectAltName, infoAccess,
		};
		const keys: Pick<LegacyCertificate, "bits" | "pubkey" | "modulus" | "exponent" | "asn1Curve" | "nistCurve"> = {};
		let key: KeyObject | undefined;
		try {
			key = this.publicKey;
		} catch (error) {
			if (error === null || typeof error !== "object" || !("code" in error) ||
				error.code !== "ERR_OSSL_X509_PUBLIC_KEY_DECODE_ERROR") throw error;
		}
		if (key !== undefined) {
			const [kind, bits, first, second] = keyInfo(key);
			if (kind === "rsa" || kind === "rsa-pss") {
				keys.modulus = first!;
				keys.exponent = `0x${BigInt(`0x${second}`).toString(16)}`;
				keys.bits = bits;
				keys.pubkey = key.export({ type: "spki", format: "der" }) as Buffer;
			} else if (kind === "ec") {
				keys.bits = bits;
				keys.pubkey = Buffer.from(this.#native._key_point());
				if (first != null) keys.asn1Curve = first;
				if (second != null) keys.nistCurve = second;
			}
		}
		return {
			...names, ...keys, valid_from: this.validFrom, valid_to: this.validTo, fingerprint: this.fingerprint,
			fingerprint256: this.fingerprint256, fingerprint512: this.fingerprint512, ext_key_usage: this.keyUsage,
			serialNumber: this.serialNumber, raw: this.raw, ca: this.ca,
		};
	}
}

// Bun exposes the X509 prototype API as enumerable, but not its name/tag.
for (let index = 0, items = ObjectGetOwnPropertyNames(X509Certificate.prototype); index < items.length; index++) {
	const name = items[index];
	if (name !== "constructor") ObjectDefineProperty(X509Certificate.prototype, name, { enumerable: true });
}
ObjectDefineProperty(X509Certificate.prototype, Symbol.toStringTag, { configurable: true, value: "X509Certificate" });

/** The SSL socket already owns a decoded certificate; do not round-trip it through DER. */
export function x509FromNative(certificate: NativeCertificate, chain?: Iterable<NativeCertificate> | null): X509Certificate {
	return new X509Certificate(certificate, kNative, chain ?? undefined);
}

/** The legacy TLS API includes a cyclic link on a self-issued root in detailed mode. */
export function x509ToLegacyObject(certificate: X509Certificate, detailed = false): LegacyCertificate {
	const result = certificate.toLegacyObject();
	if (!detailed) return result;
	let current = result;
	let cert = certificate;
	for (let issuer = cert.issuerCertificate; issuer !== undefined; issuer = cert.issuerCertificate) {
		current.issuerCertificate = issuer.toLegacyObject();
		current = current.issuerCertificate;
		cert = issuer;
	}
	if (cert.checkIssued(cert)) current.issuerCertificate = current;
	return result;
}
