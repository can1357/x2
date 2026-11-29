import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { invalidArgType, invalidArgValue } from "internal:errors";
import { parseTransform } from "internal:bun/sql-shared";
import type { Adapter, Transform, TransformInput } from "internal:bun/sql-shared";

type Password = string | (() => string | Promise<string>);
export type TLSOptions = { caFile?: string; certFile?: string; keyFile?: string; passphrase?: string; serverName?: string; servername?: string; rejectUnauthorized?: boolean; ca?: unknown; cert?: unknown; key?: unknown; checkServerIdentity?: unknown };
type Callback = (error: Error | null) => void;
export type Options = {
	adapter?: Adapter; filename?: string; url?: string | URL;
	readonly?: boolean; readwrite?: boolean; readOnly?: boolean; create?: boolean; safeIntegers?: boolean; strict?: boolean;
	hostname?: string; host?: string; port?: number | string; username?: string; user?: string; password?: Password; pass?: Password;
	database?: string; db?: string; path?: string; socket?: string; tls?: boolean | TLSOptions | Blob | string; ssl?: boolean | TLSOptions | string;
	connection?: Record<string, string | number | boolean>; max?: number; idleTimeout?: number; idle_timeout?: number; connectionTimeout?: number;
	connection_timeout?: number; connectTimeout?: number; connect_timeout?: number; maxLifetime?: number; max_lifetime?: number;
	bigint?: boolean; prepare?: boolean; foundRows?: boolean; allowPublicKeyRetrieval?: boolean; channelBinding?: string;
	transform?: TransformInput; onconnect?: Callback; onclose?: Callback;
};
export type SQLiteOptions = Omit<Options, "transform"> & { adapter: "sqlite"; filename: string; transform?: Transform };
export type ServerOptions = {
	adapter: Exclude<Adapter, "sqlite">; hostname: string; port: number; username: string; password: Password; database: string;
	tls: TLSOptions | undefined; sslMode: number; bigint?: boolean; query: string; prepare: boolean; allowPublicKeyRetrieval: boolean;
	foundRows: boolean; channelBinding: string; max: number; idleTimeout?: number; connectionTimeout?: number; maxLifetime?: number;
	path?: string; transform?: Transform; onconnect?: Callback; onclose?: Callback;
};
export type ParsedOptions = SQLiteOptions | ServerOptions;

const memory = ":memory:";
const adapters = `"postgres", "sqlite", "mysql", "mariadb"`;
const schemePattern = /^[a-z][a-z0-9+.-]*$/i;
const environmentURLs: [Adapter | null, ...string[]][] = [
	[null, "DATABASE_URL", "DATABASEURL", "TLS_DATABASE_URL"],
	["postgres", "POSTGRES_URL", "PGURL", "PG_URL", "TLS_POSTGRES_DATABASE_URL"],
	["mysql", "MYSQL_URL", "MYSQLURL", "TLS_MYSQL_DATABASE_URL"],
	["mariadb", "MARIADB_URL", "MARIADBURL", "TLS_MARIADB_DATABASE_URL"],
	["sqlite", "SQLITE_URL", "SQLITEURL"],
];
function env(name: string): string | undefined { return Object.hasOwn(process.env, name) ? process.env[name] : undefined; }
function envOf(prefix: string, name: string): string | undefined { return env(`${prefix}_${name}`) || env(prefix + name); }
function sqlitePrefix(text: string): string {
	const start = text.slice(0, 9).toLowerCase();
	return ["sqlite://", "sqlite:", "file://", "file:"].find(prefix => start.startsWith(prefix)) || "";
}
function scheme(text: string | URL): string {
	if (text instanceof URL) return text.protocol.slice(0, -1);
	if (text === memory || sqlitePrefix(text)) return "sqlite";
	const index = text.indexOf("://");
	return index < 0 ? "" : text.slice(0, index).trim().toLowerCase();
}
function adapterOf(scheme: string): Adapter | null {
	switch (scheme) {
		case "postgresql": case "postgres": return "postgres";
		case "mysql2": case "mysql": return "mysql";
		case "mariadb": return "mariadb";
		case "file": case "sqlite": return "sqlite";
		default: return null;
	}
}
function isMySQL(adapter: Adapter | null): boolean { return adapter === "mysql" || adapter === "mariadb"; }
function sslMode(value: string | undefined): number {
	switch (String(value || "disable").toLowerCase()) {
		case "disable": case "disabled": return 0;
		case "allow": case "prefer": case "preferred": return 1;
		case "require": case "required": return 2;
		case "verify-ca": case "verify_ca": return 3;
		case "verify-full": case "verify_full": case "verify-identity": case "verify_identity": return 4;
		default: throw invalidArgValue("sslmode", value, "must be one of: disable, allow, prefer, require, verify-ca, verify-full");
	}
}
function refuseChannelBinding(adapter: Adapter, value: unknown): void {
	if (value === "require") throw invalidArgValue("channelBinding", value, `is not supported by the ${adapter} adapter: channel binding is a PostgreSQL feature`);
}
function hasServerOptions(o: Options): boolean {
	return !!(o.hostname || o.host || o.port || o.username || o.user || o.password || o.pass || o.database || o.db || o.path || o.socket || o.tls || o.ssl);
}
type Environment = { target: string | null; implied: Adapter | null; secure: boolean; ignored?: [string, boolean] };
function environment(adapter: Adapter | null, server: boolean): Environment {
	let secure = false;
	let ignored: [string, boolean] | undefined;
	for (const [implied, ...keys] of environmentURLs) {
		if (implied && (adapter ? implied !== adapter : server && implied === "sqlite")) continue;
		for (const key of keys) {
			const target = env(key);
			if (!target) continue;
			const tls = key.startsWith("TLS_");
			const named = adapterOf(scheme(target));
			const foreign = !server && !implied && adapter && named && adapter !== named && !(isMySQL(adapter) && isMySQL(named));
			if (foreign && adapter !== "sqlite" && named !== "sqlite") {
				if (URL.parse(target)?.hostname) { ignored ??= [target, tls]; continue; }
			} else if (foreign || (server && named === "sqlite")) { secure ||= tls; continue; }
			return { target, implied: named === "sqlite" ? named : implied, secure: secure || tls, ignored };
		}
	}
	return { target: null, implied: null, secure, ignored };
}

const targets = ["adapter", "filename", "url"] as const;
const sqliteKeys = ["readonly", "create", "safeIntegers"] as const;
const serverKeys = ["hostname", "host", "port", "username", "user", "password", "pass", "database", "db", "path", "socket", "tls", "ssl", "connection", "max", "idleTimeout", "idle_timeout", "connectionTimeout", "connection_timeout", "connectTimeout", "connect_timeout", "maxLifetime", "max_lifetime", "bigint", "prepare", "allowPublicKeyRetrieval", "foundRows", "channelBinding", "transform", "onconnect", "onclose"] as const;
function inherited<K extends keyof Options>(out: Options, source: Options, keys: readonly K[]): void {
	for (const key of keys) {
		if (Object.hasOwn(out, key)) continue;
		if (Object.hasOwn(Object.prototype, key)) {
			let origin: object | null = source;
			while (origin && origin !== Object.prototype && !Object.hasOwn(origin, key)) origin = Object.getPrototypeOf(origin);
			if (!origin || origin === Object.prototype) continue;
		}
		const value = source[key];
		if (value !== undefined) out[key] = value;
	}
}

export function parseOptions(first: Options | string | URL | null | undefined, second: Options = {}): ParsedOptions {
	let target = typeof first === "string" || first instanceof URL ? first : null;
	const own = target === null && first !== null && first !== undefined && typeof first === "object" ? first : undefined;
	const options = { __proto__: null, ...own, ...second };
	const useEnv = target === null;
	if (!own && second) inherited(options, second, targets);
	const explicit = options.adapter || null;
	if (explicit && explicit !== "postgres" && explicit !== "sqlite" && !isMySQL(explicit)) throw new Error(`Unsupported adapter: ${explicit}. Supported adapters: ${adapters}`);
	const filename = !explicit || explicit === "sqlite" ? options.filename : undefined;
	target = filename || options.url || target || null;
	let adapter = explicit || (target && adapterOf(scheme(target)));
	if (!own && second) {
		if (explicit === "sqlite") inherited(options, second, sqliteKeys);
		else {
			const implied = !explicit && adapter !== "sqlite" && useEnv ? environment(null, false).implied : null;
			if (explicit || (implied !== null && implied !== "sqlite")) inherited(options, second, serverKeys);
		}
	}
	if (!adapter && filename && !hasServerOptions(options)) adapter = "sqlite";
	let context: Environment | undefined;
	if (useEnv) {
		context = environment(explicit, adapter !== "sqlite" && !!(target || options.hostname || options.host || options.path || options.socket));
		target ||= context.target;
		if (!adapter || (!explicit && context.implied && isMySQL(adapter) && isMySQL(context.implied))) adapter = context.implied;
	}
	if (!adapter) {
		const name = target === null ? "" : scheme(target);
		adapter = !name || name === "http" || name === "https" || name === "ftp" ? "postgres" : adapterOf(name);
		if (!adapter) throw new Error(`Unsupported protocol: ${schemePattern.test(name) ? name : "[REDACTED]"}. Supported adapters: ${adapters}`);
	}
	if (adapter === "sqlite") return sqlite(target, options);
	return server(adapter, target, options, context?.secure ?? false, target === null ? context?.ignored : undefined);
}

function sqlite(target: string | URL | null, options: Options): SQLiteOptions {
	if ("readOnly" in options) throw new TypeError('Misspelled option "readOnly" should be "readonly"');
	let filename = (target instanceof URL ? target.href : target || "").trim();
	const prefix = sqlitePrefix(filename);
	let access = 0;
	let binding = options.channelBinding;
	const mark = filename.indexOf("?");
	if (mark >= 0) {
		let query = filename.slice(mark + 1);
		filename = filename.slice(0, mark);
		const hash = query.indexOf("#");
		if (hash >= 0) {
			if (new URLSearchParams(query.slice(hash + 1)).getAll("mode").includes("ro")) access = 1;
			query = query.slice(0, hash);
		}
		const parameters = new URLSearchParams(query);
		binding ||= parameters.get("channel_binding") ?? undefined;
		for (const value of parameters.getAll("mode")) {
			if (value === "memory") continue;
			const rank = value === "ro" ? 1 : value === "rw" ? 2 : value === "rwc" ? 3 : 0;
			if (!rank) throw invalidArgValue("mode", value, "must be one of: ro, rw, rwc, memory");
			if (!access || rank < access) access = rank;
		}
	}
	refuseChannelBinding("sqlite", binding);
	if (filename.toLowerCase() === "sqlite:memory") filename = memory;
	else if (prefix === "file://") {
		try { filename = fileURLToPath(filename); } catch { filename = filename.slice(prefix.length); }
	} else filename = filename.slice(prefix.length);
	const { transform, ...rest } = options;
	const result: SQLiteOptions = { ...rest, adapter: "sqlite", filename: filename || memory };
	if (access) {
		if (options.readonly === undefined) result.readonly = access === 1;
		if (access !== 1 && options.create === undefined) result.create = access === 3;
	}
	if (options.readwrite !== undefined && !options.readwrite) result.readonly = true;
	const safe = options.safeIntegers ?? options.bigint;
	if (safe !== undefined) result.safeIntegers = safe;
	if (transform != null) result.transform = parseTransform(transform);
	return result;
}

function serverURL(target: string | URL, adapter: Adapter, explicit?: Adapter): [URL, string] {
	if (target instanceof URL) return [target, target.hostname];
	const text = target.includes("://") ? target : `${adapter}://${target}`;
	let url: URL;
	try { url = new URL(text); } catch {
		const start = text.indexOf("://") + 3;
		let end = start;
		while (end < text.length && !"/?#".includes(text[end])) end++;
		const host = Math.max(start, text.lastIndexOf("@", end) + 1);
		if (end > start && (host === end || text[host] === ":")) {
			const candidate = URL.parse(text.slice(0, host) + "localhost" + text.slice(host));
			if (candidate) return [candidate, ""];
		}
		const proto = text.slice(0, start - 3);
		const input = schemePattern.test(proto) ? `${proto}://${text.startsWith(memory, start) ? memory : "[REDACTED]"}` : "[REDACTED]";
		if (explicit && text.includes("sqlite")) throw new Error(`Invalid URL '${input}' for ${explicit}. Did you mean to specify \`{ adapter: "sqlite" }\`?`);
		throw Object.assign(new TypeError("Invalid URL"), { code: "ERR_INVALID_URL", input });
	}
	return [url, /^%2f/i.test(url.hostname) ? decodeURIComponent(url.hostname) : url.hostname];
}
function seconds(name: string, value: unknown): number | undefined {
	if (value == null) return undefined;
	const number = Number(value);
	if (number > 2 ** 31 || number < 0 || Number.isNaN(number)) throw invalidArgValue(`options.${name}`, number, "must be a non-negative integer less than 2^31");
	return number * 1000;
}
function bool(value: string | undefined): boolean | undefined { return value ? value !== "false" && value !== "0" : undefined; }
const knownQuery = { path: true, socket: true, connect_timeout: true, idle_timeout: true, max_lifetime: true, max: true, prepare: true, foundrows: true, channel_binding: true, sslmode: true, "ssl-mode": true, ssl_mode: true, ssl: true, tls: true };
const libpqQuery = { host: true, port: true, user: true, password: true, dbname: true, sslrootcert: true, sslcert: true, sslkey: true, sslpassword: true, keepalives: true, keepalives_idle: true, keepalives_interval: true, keepalives_count: true, tcp_user_timeout: true, target_session_attrs: true, load_balance_hosts: true, fallback_application_name: true, sslnegotiation: true, sslcompression: true, gssencmode: true };
function parameter(parameters: Map<string, string>, key: string, raw: unknown, option: string): void {
	const value = String(raw);
	if (key.includes("\0") || value.includes("\0")) throw invalidArgValue(option, "[REDACTED]", "must not contain null bytes");
	parameters.set(key, value);
}
function inspectOptions(this: ServerOptions) {
	const copy = { ...this };
	if (copy.password) copy.password = "[REDACTED]";
	if (copy.tls) {
		copy.tls = { ...copy.tls };
		if (copy.tls.key) copy.tls.key = "[REDACTED]";
		if (copy.tls.passphrase) copy.tls.passphrase = "[REDACTED]";
	}
	return copy;
}

function server(adapter: ServerOptions["adapter"], target: string | URL | null, o: Options, secure: boolean, ignored?: [string, boolean]): ServerOptions {
	const pg = adapter === "postgres";
	const prefix = pg ? "PG" : adapter.toUpperCase();
	const [url, urlHost] = target === null ? [null, ""] : serverURL(target, adapter, o.adapter);
	const q = new Map<string, string>();
	const parameters = new Map<string, string>();
	if (pg) {
		const appName = env("PGAPPNAME"), startup = env("PGOPTIONS");
		if (appName) parameters.set("application_name", appName);
		if (startup) parameters.set("options", startup);
	}
	if (url) for (const [key, value] of url.searchParams) {
		const lower = key.toLowerCase();
		if (Object.hasOwn(knownQuery, lower) || (pg && Object.hasOwn(libpqQuery, lower) && !(lower === "gssencmode" && value === "require"))) {
			if (value) q.set(lower, value);
		} else parameter(parameters, key, value, `options.${key}`);
	}
	if (o.connection && typeof o.connection === "object") for (const key in o.connection) {
		if (o.connection[key] !== undefined && !(Object.hasOwn(Object.prototype, key) && !Object.hasOwn(o.connection, key))) parameter(parameters, key, o.connection[key], `options.connection.${key}`);
	}
	let query = "";
	for (const [key, value] of parameters) query += `${key}\0${value}\0`;
	let hostname = o.hostname || o.host || q.get("host") || urlHost || envOf(prefix, "HOST") || "localhost";
	const port = Number(o.port || q.get("port") || url?.port || envOf(prefix, "PORT") || (pg ? 5432 : 3306));
	if (!Number.isSafeInteger(port) || port < 1 || port > 65535) throw invalidArgValue("port", port, "must be a non-negative integer between 1 and 65535");
	const username = o.username || o.user || q.get("user") || decodeURIComponent(url?.username || "") || (pg && env("PGUSERNAME")) || envOf(prefix, "USER") || env("USER") || env("USERNAME") || (pg ? "postgres" : "root");
	const password = o.password || o.pass || q.get("password") || decodeURIComponent(url?.password || "") || envOf(prefix, "PASSWORD") || "";
	const unix = url?.protocol === "unix:";
	const database = o.database || o.db || envOf(prefix, "DATABASE") || q.get("dbname") || (!unix && decodeURIComponent(url?.pathname.slice(1) || "")) || (pg ? username : "");
	let path = o.path || (typeof o.socket === "string" && o.socket) || q.get("path") || q.get("socket") || (unix && url?.pathname) || "";
	const hostIsPath = !path && hostname.startsWith("/");
	if (hostIsPath) { path = hostname; hostname = "localhost"; }
	if (pg && path && !path.includes("/.s.PGSQL.")) {
		let directory = hostIsPath;
		if (!directory) try { directory = statSync(path).isDirectory(); } catch {}
		if (directory) path += `/.s.PGSQL.${port}`;
	}
	const max = Number(o.max ?? q.get("max") ?? 10);
	if (max > 2 ** 31 || max < 1 || Number.isNaN(max)) throw invalidArgValue("options.max", max, "must be a non-negative integer between 1 and 2^31");
	const prepare = (o.prepare ?? (pg ? bool(q.get("prepare")) : undefined)) !== false;
	if (!prepare && adapter === "mysql") throw invalidArgValue("options.prepare", false, "prepared: false is not supported in MySQL");
	const binding = o.channelBinding || q.get("channel_binding") || (pg && env("PGCHANNELBINDING")) || "disable";
	if (binding !== "disable" && binding !== "prefer" && binding !== "require") throw invalidArgValue("channelBinding", binding, "must be one of: disable, prefer, require");
	if (!pg) refuseChannelBinding(adapter, binding);
	if (o.onconnect !== undefined && typeof o.onconnect !== "function") throw invalidArgType("onconnect", "function", o.onconnect);
	if (o.onclose !== undefined && typeof o.onclose !== "function") throw invalidArgType("onclose", "function", o.onclose);

	let mode = Math.max(secure ? 2 : 0, pg ? sslMode(envOf(prefix, "SSLMODE")) : 0);
	const urlMode = q.get("sslmode") || q.get("ssl-mode") || q.get("ssl_mode");
	if (urlMode) mode = sslMode(urlMode);
	const urlTLS = q.get("ssl") || q.get("tls");
	let tls: TLSOptions | undefined;
	if (urlTLS) {
		const value = urlTLS.toLowerCase();
		if (value === "true" || value === "1") tls = {};
		else if (value === "false" || value === "0") mode = 0;
		else mode = sslMode(value);
	}
	const caFile = q.get("sslrootcert"), certFile = q.get("sslcert"), keyFile = q.get("sslkey"), passphrase = q.get("sslpassword");
	if (caFile || certFile || keyFile || passphrase) {
		tls ??= {};
		if (caFile === "system") tls.rejectUnauthorized = true;
		else if (caFile) tls.caFile = caFile;
		if (certFile) tls.certFile = certFile;
		if (keyFile) tls.keyFile = keyFile;
		if (passphrase) tls.passphrase = passphrase;
	}
	const specifiedTLS = o.tls || o.ssl;
	if (typeof specifiedTLS === "string") { mode = sslMode(specifiedTLS); ignored = undefined; }
	else if (!specifiedTLS && (o.tls === false || o.ssl === false)) { mode = 0; tls = undefined; ignored = undefined; }
	else if (specifiedTLS instanceof Blob) tls = { ...tls, ca: specifiedTLS };
	else if (specifiedTLS && typeof specifiedTLS === "object") tls = { ...tls, ...specifiedTLS };
	else if (specifiedTLS === true) tls ??= {};
	if (tls && mode <= 1) mode = 2;
	if (tls?.checkServerIdentity !== undefined && typeof tls.checkServerIdentity !== "function") throw invalidArgType("tls.checkServerIdentity", "function", tls.checkServerIdentity);
	if (mode && mode < 3 && (tls?.rejectUnauthorized || (tls?.rejectUnauthorized !== false && (tls?.ca || tls?.caFile || tls?.checkServerIdentity)))) mode = 4;
	if (ignored) {
		const search = URL.parse(ignored[0])?.searchParams;
		const value = search?.get("sslmode");
		if (value) mode = Math.max(mode, sslMode(value));
		else if (ignored[1] || search?.get("tls") === "true" || search?.get("ssl") === "true") mode = Math.max(mode, 2);
	}
	if (o.tls && typeof o.ssl === "string") mode = Math.max(mode, sslMode(o.ssl));
	if (pg && path) { mode = 0; tls = undefined; }
	else if (mode) { tls ??= {}; tls.serverName ||= tls.servername || hostname; }

	const result: ServerOptions = { adapter, hostname, port, username, password, database, tls, prepare, allowPublicKeyRetrieval: o.allowPublicKeyRetrieval === true, foundRows: !!(o.foundRows ?? bool(q.get("foundrows"))), channelBinding: binding, bigint: o.bigint, sslMode: mode, query, max };
	Object.defineProperty(result, Symbol.for("nodejs.util.inspect.custom"), { value: inspectOptions, configurable: true, writable: true });
	const idle = seconds("idle_timeout", o.idleTimeout ?? o.idle_timeout ?? q.get("idle_timeout"));
	const timeout = seconds("connection_timeout", o.connectionTimeout ?? o.connection_timeout ?? o.connectTimeout ?? o.connect_timeout ?? q.get("connect_timeout") ?? (pg ? env("PGCONNECT_TIMEOUT") : undefined));
	const lifetime = seconds("max_lifetime", o.maxLifetime ?? o.max_lifetime ?? q.get("max_lifetime"));
	if (idle !== undefined) result.idleTimeout = idle;
	if (timeout !== undefined) result.connectionTimeout = timeout;
	if (lifetime !== undefined) result.maxLifetime = lifetime;
	if (o.onconnect !== undefined) result.onconnect = o.onconnect;
	if (o.onclose !== undefined) result.onclose = o.onclose;
	if (o.transform != null) result.transform = parseTransform(o.transform);
	if (path) result.path = path;
	return result;
}
