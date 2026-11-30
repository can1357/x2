import { dlopen, ptr, read, toArrayBuffer, CString } from "bun:ffi";
import { Buffer } from "node:buffer";
import { lookup } from "node:dns/promises";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { invalidArgType, invalidArgValue } from "internal:errors";
import { PgArray, Query } from "internal:bun/sql-query";
import type { QueryResult } from "internal:bun/sql-query";
import { dbError, makeRow, PostgresError, Results } from "internal:bun/sql-shared";
import type { Bindings, Connection, Mode } from "internal:bun/sql-shared";
import type { ServerOptions } from "internal:bun/sql-options";

type Pointer = number | null;
type CType = "ptr" | "cstring" | "i32" | "u32" | "void";
type Param<T> = T extends "ptr" ? Pointer | ArrayBufferView : T extends "cstring" ? string | null : number;
type Ret<T> = T extends "ptr" ? Pointer : T extends "cstring" ? string | null : T extends "void" ? void : number;
type SymbolTable = Record<string, { args: CType[]; returns: CType }>;
type Args<T extends CType[]> = { [I in keyof T]: Param<T[I]> };
type Symbols<T extends SymbolTable> = { [K in keyof T]: (...args: Args<T[K]["args"]>) => Ret<T[K]["returns"]> };
function abi<R extends CType, T extends CType[]>(returns: R, ...args: T) { return { args, returns }; }
const libpqSymbols = {
	PQlibVersion: abi("i32"), PQconnectStartParams: abi("ptr", "ptr", "ptr", "i32"), PQconnectPoll: abi("i32", "ptr"), PQsetnonblocking: abi("i32", "ptr", "i32"),
	PQstatus: abi("i32", "ptr"), PQsocket: abi("i32", "ptr"), PQerrorMessage: abi("cstring", "ptr"), PQsetErrorVerbosity: abi("i32", "ptr", "i32"), PQfinish: abi("void", "ptr"),
	PQsendQuery: abi("i32", "ptr", "cstring"),
	PQsendPrepare: abi("i32", "ptr", "cstring", "cstring", "i32", "ptr"), PQsendDescribePrepared: abi("i32", "ptr", "cstring"),
	PQsendQueryPrepared: abi("i32", "ptr", "cstring", "i32", "ptr", "ptr", "ptr", "i32"),
	PQisBusy: abi("i32", "ptr"), PQconsumeInput: abi("i32", "ptr"), PQgetResult: abi("ptr", "ptr"),
	PQresultStatus: abi("i32", "ptr"), PQresultErrorField: abi("cstring", "ptr", "i32"), PQresultErrorMessage: abi("cstring", "ptr"),
	PQcmdStatus: abi("cstring", "ptr"), PQcmdTuples: abi("cstring", "ptr"), PQnfields: abi("i32", "ptr"), PQntuples: abi("i32", "ptr"),
	PQfname: abi("cstring", "ptr", "i32"), PQftype: abi("u32", "ptr", "i32"), PQftable: abi("u32", "ptr", "i32"), PQftablecol: abi("i32", "ptr", "i32"),
	PQgetisnull: abi("i32", "ptr", "i32", "i32"), PQgetvalue: abi("ptr", "ptr", "i32", "i32"), PQgetlength: abi("i32", "ptr", "i32", "i32"),
	PQnparams: abi("i32", "ptr"), PQparamtype: abi("u32", "ptr", "i32"), PQclear: abi("void", "ptr"), PQflush: abi("i32", "ptr"),
	PQtransactionStatus: abi("i32", "ptr"), PQgetCancel: abi("ptr", "ptr"), PQcancel: abi("i32", "ptr", "ptr", "i32"), PQfreeCancel: abi("void", "ptr"),
	PQgetCopyData: abi("i32", "ptr", "ptr", "i32"), PQputCopyData: abi("i32", "ptr", "ptr", "i32"), PQputCopyEnd: abi("i32", "ptr", "cstring"),
	PQnotifies: abi("ptr", "ptr"), PQfreemem: abi("void", "ptr"),
};
const pollSymbols = { poll: abi("i32", "ptr", "u32", "i32") };
let library: Symbols<typeof libpqSymbols> | undefined;
let poll: Symbols<typeof pollSymbols>["poll"] | undefined;
function loadNative(): Symbols<typeof libpqSymbols> {
	if (library) return library;
	const system = process.platform === "darwin";
	const installed = system ? ["libpq.5.dylib", "libpq.dylib", "/opt/homebrew/opt/libpq/lib/libpq.dylib", "/usr/local/opt/libpq/lib/libpq.dylib", "/opt/local/lib/postgresql18/libpq.dylib"] : ["libpq.so.5", "libpq.so"];
	let cause: unknown;
	for (const name of installed) {
		try {
			const pq = dlopen(name, libpqSymbols);
			try { poll ??= dlopen(system ? "/usr/lib/libSystem.B.dylib" : "libc.so.6", pollSymbols).symbols.poll; }
			catch (error) { pq.close(); throw error; }
			return library = pq.symbols;
		} catch (error) { cause = error; }
	}
	const error = dbError("postgres", "CLIENT_LIBRARY_NOT_FOUND", "The PostgreSQL adapter requires the system libpq client library");
	Object.defineProperty(error, "cause", { value: cause, configurable: true, writable: true });
	throw error;
}

const READ = 1, WRITE = 4;
const copyIn = 4, copyOut = 3;
const endianProbe = new Uint16Array(1);
endianProbe[0] = 1;
const nativeEndian = new Uint8Array(endianProbe.buffer)[0] === 1;
async function waitSocket(fd: number, event: number, alive: () => boolean, deadline = Infinity): Promise<void> {
	if (fd < 0) throw dbError("postgres", "CONNECTION_CLOSED", "Connection closed");
	const buffer = new Uint8Array(8);
	const descriptor = new DataView(buffer.buffer);
	descriptor.setInt32(0, fd, nativeEndian);
	descriptor.setInt16(4, event, nativeEndian);
	while (alive()) {
		if (Date.now() >= deadline) throw dbError("postgres", "CONNECTION_TIMEOUT", "Connection timed out");
		if (poll?.(buffer, 1, 0) === 1) return;
		const { promise, resolve } = Promise.withResolvers<void>();
		setTimeout(resolve, 2);
		await promise;
	}
	throw dbError("postgres", "CONNECTION_CLOSED", "Connection closed");
}

/** Own one backing allocation for the C pointer table and the referenced strings. */
function strings(values: (string | null)[], terminate = false): Buffer {
	const table = (values.length + Number(terminate)) * 8;
	let size = table;
	for (const value of values) {
		if (value === null) continue;
		if (value.includes("\0")) throw invalidArgValue("value", "[REDACTED]", "must not contain null bytes");
		size += Buffer.byteLength(value) + 1;
	}
	const buffer = Buffer.alloc(size);
	const pointers = new BigUint64Array(buffer.buffer, buffer.byteOffset, table / 8);
	const address = BigInt(ptr(buffer));
	for (let i = 0, offset = table; i < values.length; i++) {
		const value = values[i];
		if (value === null) continue;
		pointers[i] = address + BigInt(offset);
		offset += buffer.write(value, offset, "utf8") + 1;
	}
	return buffer;
}

const modeNames = ["disable", "prefer", "require", "verify-ca", "verify-full"];
async function pem(value: unknown): Promise<string | Uint8Array | undefined> {
	if (typeof value === "string") return value;
	if (value instanceof Uint8Array) return value;
	if (value instanceof Blob) return new Uint8Array(await value.arrayBuffer());
	if (Array.isArray(value)) {
		const parts = await Promise.all(value.map(pem));
		return Buffer.concat(parts.flatMap(part => part === undefined ? [] : [Buffer.from(part), Buffer.from("\n")]));
	}
	return undefined;
}

function failure(lib: Symbols<typeof libpqSymbols>, connection: number, opening: boolean): Error {
	const message = lib.PQerrorMessage(connection)?.trim() || "Connection closed";
	if (opening) {
		if (/Connection refused/i.test(message)) return dbError("postgres", "CONNECTION_REFUSED", message);
		if (/timeout expired/i.test(message)) return dbError("postgres", "CONNECTION_TIMEOUT", message);
		const reported = /(?:FATAL|PANIC):\s*([0-9A-Z]{5}):\s*([^\r\n]+)/.exec(message);
		if (reported) return new PostgresError(reported[2], { code: "ERR_POSTGRES_SERVER_ERROR", errno: reported[1] });
		if (/password authentication failed/i.test(message)) return new PostgresError(message, { code: "ERR_POSTGRES_SERVER_ERROR", errno: "28P01" });
	}
	return dbError("postgres", opening ? "CONNECTION_FAILED" : "CONNECTION_CLOSED", message);
}

export async function openPostgres(options: ServerOptions, signal?: AbortSignal): Promise<PostgresConnection> {
	if (signal?.aborted) throw signal.reason;
	const lib = loadNative();
	const tls = options.tls;
	const supplied = typeof options.password === "function" ? options.password() : options.password;
	const password = String((await supplied) || "");
	if (signal?.aborted) throw signal.reason;
	const socketAt = options.path?.lastIndexOf("/.s.PGSQL.") ?? -1;
	if (options.path && !options.path.startsWith("/")) throw invalidArgValue("path", options.path, "must be an absolute Unix socket path");
	if (tls?.checkServerIdentity) throw dbError("postgres", "TLS_OPTION_UNSUPPORTED", "libpq does not support a JavaScript checkServerIdentity callback");
	let sslMode = modeNames[options.sslMode];
	if (tls?.rejectUnauthorized === false && options.sslMode >= 3) sslMode = "require";
	let host = socketAt >= 0 ? options.path?.slice(0, socketAt) || "/" : options.path || options.hostname;
	if (host.startsWith("[") && host.endsWith("]")) host = host.slice(1, -1);
	const port = socketAt >= 0 ? options.path?.slice(socketAt + "/.s.PGSQL.".length) || String(options.port) : String(options.port);
	const parameters = new Map<string, string>([["host", host], ["port", port], ["user", options.username], ["password", password], ["dbname", options.database], ["sslmode", sslMode], ["client_encoding", "UTF8"]]);
	const version = lib.PQlibVersion();
	if (version >= 120000) parameters.set("gssencmode", "disable");
	if (version >= 130000) parameters.set("channel_binding", options.channelBinding);
	else if (options.channelBinding === "require") throw dbError("postgres", "TLS_OPTION_UNSUPPORTED", "Channel binding requires libpq 13 or newer");
	if (tls?.serverName && tls.serverName !== options.hostname) {
		const { address } = await lookup(host);
		parameters.set("hostaddr", address);
		parameters.set("host", tls.serverName);
	}
	const direct = options.query.split("\0");
	let startup = "";
	for (let i = 0; i + 1 < direct.length; i += 2) {
		const key = direct[i], value = direct[i + 1];
		if (key === "application_name") parameters.set(key, value);
		else if (key === "options") startup += ` ${value}`;
		else startup += ` -c ${(`${key}=${value}`).replace(/[\\\s]/g, "\\$&")}`;
	}
	if (startup) parameters.set("options", startup.trim());
	const ca = tls?.caFile ? undefined : await pem(tls?.ca);
	const cert = tls?.certFile ? undefined : await pem(tls?.cert);
	const key = tls?.keyFile ? undefined : await pem(tls?.key);
	let directory: string | undefined;
	let handle: Pointer = null;
	try {
		if (ca !== undefined || cert !== undefined || key !== undefined) directory = mkdtempSync(join(tmpdir(), "x2-libpq-"));
		for (const [parameter, path, bytes] of [
			["sslrootcert", tls?.caFile, ca], ["sslcert", tls?.certFile, cert], ["sslkey", tls?.keyFile, key],
		] as const) {
			if (path !== undefined) parameters.set(parameter, path);
			else if (directory && bytes !== undefined) {
				const generated = join(directory, parameter);
				writeFileSync(generated, bytes, { mode: 0o600 });
				parameters.set(parameter, generated);
			}
		}
		if (tls?.passphrase) parameters.set("sslpassword", tls.passphrase);
		const keywords = strings(Array.from(parameters.keys()), true), values = strings(Array.from(parameters.values()), true);
		const connected = lib.PQconnectStartParams(keywords, values, 0);
		if (connected === null) throw dbError("postgres", "CONNECTION_FAILED", "Could not allocate a PostgreSQL connection");
		handle = connected;
		if (lib.PQstatus(handle) === 1) throw failure(lib, handle, true);
		lib.PQsetErrorVerbosity(handle, 2);
		const timeout = options.connectionTimeout ?? 30_000;
		const deadline = timeout === 0 ? Infinity : Date.now() + timeout;
		for (let event = WRITE; ;) {
			try { await waitSocket(lib.PQsocket(handle), event, () => !signal?.aborted, deadline); }
			catch (error) { throw signal?.aborted ? signal.reason : error; }
			const step = lib.PQconnectPoll(handle);
			if (step === 3) break;
			if (step === 0) throw failure(lib, handle, true);
			event = step === 1 ? READ : WRITE;
		}
		if (lib.PQsetnonblocking(handle, 1) !== 0) throw failure(lib, handle, true);
		lib.PQsetErrorVerbosity(handle, 1);
		const connection = new PostgresConnection(lib, handle, options);
		handle = null;
		return connection;
	} finally {
		if (handle !== null) lib.PQfinish(handle);
		if (directory) rmSync(directory, { recursive: true, force: true });
	}
}

const errors: Record<string, string> = { C: "errno", D: "detail", H: "hint", V: "severity", P: "position", p: "internalPosition", q: "internalQuery", W: "where", s: "schema", t: "table", c: "column", d: "dataType", n: "constraint", F: "file", L: "line", R: "routine" };
const writes = /^(INSERT|UPDATE|DELETE|MERGE)$/;
const counted = /^(INSERT|UPDATE|DELETE|MERGE|SELECT|MOVE|FETCH|COPY)\b/;
const arrTypes: Record<number, number> = {
	1000: 16, 1001: 17, 1002: 18, 1003: 19, 1005: 21, 1006: 22, 1007: 23, 1008: 24, 1009: 25, 1010: 27, 1011: 28, 1012: 29, 1014: 1042, 1015: 1043, 1016: 20,
	1017: 600, 1018: 601, 1019: 602, 1020: 603, 1021: 700, 1022: 701, 1027: 604, 1028: 26, 1034: 1033, 1040: 829, 1041: 869,
	1115: 1114, 1182: 1082, 1183: 1083, 1185: 1184, 1187: 1186, 1231: 1700, 1263: 2275, 1270: 1266, 143: 142, 1561: 1560, 1563: 1562, 199: 114,
	2201: 1790, 2207: 2202, 2208: 2203, 2209: 2204, 2210: 2205, 2211: 2206, 271: 270, 2949: 2249, 2951: 2950, 3221: 3220,
	3643: 3614, 3644: 3642, 3645: 3615, 3735: 3734, 3770: 3769, 3807: 3802, 3905: 3904, 3907: 3906, 3909: 3908, 3911: 3910, 3913: 3912, 3927: 3926,
	4073: 4072, 4090: 4089, 4097: 4096, 4192: 4191, 629: 628, 651: 650, 719: 718, 775: 774, 791: 790,
	6150: 4451, 6151: 4532, 6152: 4533, 6153: 4534, 6155: 4535, 6157: 4536,
};
const typeNames: Record<number, string> = {
	1000: "BOOLEAN", 1001: "BYTEA", 1002: "CHAR", 1003: "NAME", 1009: "TEXT", 1014: "CHAR", 1015: "VARCHAR", 1005: "SMALLINT", 1006: "INT2VECTOR",
	1007: "INTEGER", 1016: "BIGINT", 1021: "REAL", 1022: "DOUBLE PRECISION", 1231: "NUMERIC", 791: "MONEY", 1028: "OID", 1010: "TID", 1011: "XID", 1012: "CID",
	199: "JSON", 3802: "JSONB", 3807: "JSONB", 4072: "JSONPATH", 4073: "JSONPATH", 143: "XML", 2951: "UUID", 1017: "POINT", 1018: "LSEG", 1019: "PATH",
	1020: "BOX", 1027: "POLYGON", 629: "LINE", 719: "CIRCLE", 651: "CIDR", 1040: "MACADDR", 1041: "INET", 775: "MACADDR8", 1182: "DATE", 1183: "TIME",
	1115: "TIMESTAMP", 1185: "TIMESTAMPTZ", 1187: "INTERVAL", 1270: "TIMETZ", 1561: "BIT", 1563: "VARBIT", 1034: "ACLITEM", 12052: "PG_DATABASE", 10052: "PG_DATABASE",
};
const isJSON = (type: number) => type === 114 || type === 3802;
function quote(text: string) { return '"' + text.replace(/[\\"]/g, "\\$&") + '"'; }
function bytes(value: unknown): Buffer | undefined {
	if (ArrayBuffer.isView(value)) return Buffer.from(value.buffer, value.byteOffset, value.byteLength);
	if (value instanceof ArrayBuffer || value instanceof SharedArrayBuffer) return Buffer.from(value);
}
function valuesArray(value: unknown): value is ArrayLike<unknown> {
	return Array.isArray(value) || ArrayBuffer.isView(value) && "length" in value;
}
function arrayLiteral(values: ArrayLike<unknown>, json: boolean, box: boolean): string {
	let result = "{";
	for (let i = 0; i < values.length; i++) {
		if (i) result += box ? ";" : ",";
		const value = values[i];
		if (value === undefined || (value === null && !json)) result += "NULL";
		else if (Array.isArray(value)) result += arrayLiteral(value, json, box);
		else if (json) { const text = typeof value === "bigint" ? String(value) : JSON.stringify(value); result += text === undefined ? "NULL" : quote(text); }
		else if (typeof value !== "object") result += quote(String(value));
		else if (value instanceof Date) result += quote(value.toISOString());
		else { const blob = bytes(value); result += quote(blob ? "\\x" + blob.toString("hex") : JSON.stringify(value)); }
	}
	return result + "}";
}
export function postgresArray(values: unknown, type?: number | string): PgArray {
	const name = typeof type === "number" ? typeNames[type] : type?.toUpperCase();
	if (name !== undefined && !/^[A-Z_][A-Z0-9_]*(\( *[0-9]+( *, *[0-9]+)* *\))?([ .][A-Z_][A-Z0-9_]*(\( *[0-9]+( *, *[0-9]+)* *\))?)*$/.test(name)) throw invalidArgValue("type", type, "must be a valid PostgreSQL type name");
	return new PgArray(valuesArray(values) ? arrayLiteral(values, name === "JSON" || name === "JSONB", name === "BOX") : String(values), name);
}
export class PostgresJSON {
	constructor(readonly value: unknown) {}
	toJSON(key: string) {
		const value = this.value;
		const hook = value == null ? undefined : Reflect.get(Object(value), "toJSON");
		return typeof hook === "function" ? Reflect.apply(hook, value, [key]) : value;
	}
}
function encode(value: unknown, type: number, prepared: boolean): string | null {
	if (value == null) return null;
	if (value instanceof PgArray) return value.serializedValues;
	if (value instanceof PostgresJSON) return JSON.stringify(value) ?? null;
	const arrayType = arrTypes[type];
	if (arrayType && valuesArray(value)) return arrayLiteral(value, isJSON(arrayType), arrayType === 603);
	if (isJSON(type)) return !prepared && (typeof value === "string" || value instanceof String) ? String(value) : typeof value === "bigint" ? String(value) : JSON.stringify(value) ?? null;
	if (typeof value === "number") {
		if (type === 20 || type === 21 || type === 23) return String(Math.round(value));
		return Object.is(value, -0) ? "-0" : String(value);
	}
	const binary = bytes(value);
	if (binary && !(value instanceof Int32Array && type !== 17)) return "\\x" + binary.toString("hex");
	if (value instanceof Date) {
		if (type === 17 && prepared) throw invalidArgType("value", "string or ArrayBufferView", value);
		const iso = Number.isNaN(value.getTime()) ? String(value) : value.toISOString();
		if (type === 1083 || type === 1266) return iso.slice(11, type === 1083 ? -1 : undefined);
		if (type === 1082) return iso.split("T")[0];
		return iso;
	}
	let result: string;
	if (typeof value === "object" && !Array.isArray(value) && !(value instanceof Int32Array) && (value.toString === undefined || value.toString === Object.prototype.toString)) {
		const json = JSON.stringify(value);
		if (json === undefined) return null;
		result = json;
	}
	else result = String(value);
	if (type === 17) {
		if (prepared && typeof value !== "string" && !(value instanceof String)) throw invalidArgType("value", "string or ArrayBufferView", value);
		return "\\x" + Buffer.from(result).toString("hex");
	}
	return result;
}

const dateTime = /^(\d+)-(\d\d)-(\d\d)(?: (\d\d:\d\d:\d\d)(?:\.(\d+))?(?:([+-]\d\d)(?::?(\d\d))?(?::?(\d\d))?)?)?( BC)?$/;

function date(text: string): Date | number {
	if (text === "infinity") return Infinity;
	if (text === "-infinity") return -Infinity;
	const match = dateTime.exec(text);
	if (!match) return new Date(text);
	const [, year, month, day, time = "00:00:00", fraction = "", hours, minutes = "00", seconds = "00", bc] = match;
	const n = bc ? 1 - Number(year) : Number(year);
	const y = n < 0 || n > 9999 ? `${n < 0 ? "-" : "+"}${String(Math.abs(n)).padStart(6, "0")}` : String(n).padStart(4, "0");
	const stamp = new Date(`${y}-${month}-${day}T${time}.${fraction.padEnd(3, "0").slice(0, 3)}${hours ? `${hours}:${minutes}` : "Z"}`);
	if (seconds !== "00" && hours) stamp.setTime(stamp.getTime() + Number(seconds) * (hours[0] === "-" ? 1000 : -1000));
	return stamp;
}
function bytea(text: string): Buffer {
	if (text.startsWith("\\x")) return Buffer.from(text.slice(2), "hex");
	const result = Buffer.allocUnsafe(text.length);
	let n = 0;
	for (let i = 0; i < text.length; i++) {
		const char = text[i];
		if (char !== "\\") result[n++] = text.charCodeAt(i);
		else if (text[++i] === "\\") result[n++] = 92;
		else { result[n++] = Number.parseInt(text.slice(i, i + 3), 8); i += 2; }
	}
	return result.subarray(0, n);
}
function decodeArray(text: string, type: number, bigint: boolean, binary: boolean): unknown {
	let index = text.indexOf("{");
	if (index < 0) return text;
	const separator = type === 603 ? ";" : ",";
	function level(): unknown[] {
		const cells: unknown[] = [];
		index++;
		while (index < text.length && text[index] !== "}") {
			if (text[index] === "{") cells.push(level());
			else {
				let value = "";
				const quoted = text[index] === '"';
				if (quoted) index++;
				while (index < text.length) {
					const char = text[index];
					if (quoted ? char === '"' : char === separator || char === "}") break;
					index++;
					value += char === "\\" ? text[index++] : char;
				}
				if (quoted) index++;
				cells.push(!quoted && value.toUpperCase() === "NULL" ? null : decode(value, type, bigint, binary));
			}
			if (text[index] === separator) index++;
			else if (text[index] !== "}") throw new Error("Invalid PostgreSQL array value");
		}
		index++;
		return cells;
	}
	const value = level();
	if (binary && value.every(cell => Array.isArray(cell) || typeof cell === "number")) {
		const project = (cells: unknown[]): unknown => {
			if (cells.length && cells.every(cell => typeof cell === "number")) return type === 23 ? Int32Array.from(cells, Number) : Float32Array.from(cells, Number);
			return cells.map(cell => Array.isArray(cell) ? project(cell) : cell);
		};
		return project(value);
	}
	return value;
}
function decode(text: string, type: number, bigint: boolean, binary: boolean): unknown {
	switch (type) {
		case 16: return text === "t";
		case 17: return bytea(text);
		case 20: return bigint ? BigInt(text) : text;
		case 21: case 23: case 26: case 28: case 29: case 701: return Number(text);
		case 700: return binary ? Math.fround(Number(text)) : Number(text);
		case 1082: case 1114: case 1184: return date(text);
		case 114: case 3802: return JSON.parse(text);
	}
	const element = arrTypes[type];
	return element === undefined ? text : decodeArray(text, element, bigint, binary && (type === 1007 || type === 1021));
}

function rawNumeric(text: string): Buffer | undefined {
	const special = text === "NaN" ? 0xc000 : text === "Infinity" ? 0xd000 : text === "-Infinity" ? 0xf000 : 0;
	if (special) {
		const bytes = Buffer.alloc(8);
		bytes.writeUInt16BE(special, 4);
		return bytes;
	}
	const match = /^(-?)(\d+)(?:\.(\d+))?$/.exec(text);
	if (!match) return;
	const [, negative, integer, fraction = ""] = match;
	const intGroups = Math.ceil(integer.length / 4);
	const digits = integer.padStart(intGroups * 4, "0") + fraction.padEnd(Math.ceil(fraction.length / 4) * 4, "0");
	let from = 0, to = digits.length;
	while (from < to && digits.slice(from, from + 4) === "0000") from += 4;
	while (from < to && digits.slice(to - 4, to) === "0000") to -= 4;
	const count = (to - from) / 4;
	const bytes = Buffer.allocUnsafe(8 + count * 2);
	bytes.writeUInt16BE(count, 0);
	bytes.writeInt16BE(count ? intGroups - from / 4 - 1 : 0, 2);
	bytes.writeUInt16BE(negative && count ? 0x4000 : 0, 4);
	bytes.writeUInt16BE(fraction.length, 6);
	for (let i = 0; i < count; i++) bytes.writeUInt16BE(Number(digits.slice(from + 4 * i, from + 4 * (i + 1))), 8 + 2 * i);
	return bytes;
}

function rawTime(text: string, type: number): Buffer | undefined {
	let micros: bigint;
	if (text === "infinity") micros = 9223372036854775807n;
	else if (text === "-infinity") micros = -9223372036854775808n;
	else if (type === 1083) {
		const match = /^(\d\d):(\d\d):(\d\d)(?:\.(\d+))?$/.exec(text);
		if (!match) return;
		const [, hours, minutes, seconds, fraction = ""] = match;
		micros = BigInt(Number(hours) * 3600 + Number(minutes) * 60 + Number(seconds)) * 1_000_000n + BigInt(fraction.padEnd(6, "0"));
	} else {
		const match = dateTime.exec(text);
		if (!match) return;
		const [, year, month, day, time = "00:00:00", fraction = "", zone, zoneMinutes = "0", zoneSeconds = "0", bc] = match;
		const [hours, minutes, seconds] = time.split(":").map(Number);
		const m = Number(month);
		const y = (bc ? 1 - Number(year) : Number(year)) - Number(m <= 2);
		const era = Math.floor(y / 400), inEra = y - era * 400;
		const dayOfYear = Math.floor((153 * (m > 2 ? m - 3 : m + 9) + 2) / 5) + Number(day) - 1;
		const days = era * 146097 + inEra * 365 + Math.floor(inEra / 4) - Math.floor(inEra / 100) + dayOfYear - 730425;
		const offset = zone ? Number(zone) * 3600 + (Number(zoneMinutes) * 60 + Number(zoneSeconds)) * (zone.startsWith("-") ? -1 : 1) : 0;
		micros = BigInt(days * 86400 + hours * 3600 + minutes * 60 + seconds - offset) * 1_000_000n + BigInt(fraction.padEnd(6, "0"));
	}
	const bytes = Buffer.allocUnsafe(8);
	bytes.writeBigInt64BE(micros);
	return bytes;
}

function rawArray(text: string, type: number): Buffer | undefined {
	const value = decodeArray(text, type, false, false);
	if (!Array.isArray(value)) return;
	const bounds = text.startsWith("[") ? text.slice(0, text.indexOf("=")) : "";
	const lower: number[] = [];
	for (const match of bounds.matchAll(/\[(-?\d+):-?\d+\]/g)) lower.push(Number(match[1]));
	const dimensions: number[] = [];
	for (let dimension = value; Array.isArray(dimension) && dimension.length; dimension = dimension[0]) dimensions.push(dimension.length);
	const cells = value.flat(Infinity);
	let nulls = 0;
	for (const cell of cells) if (cell === null) nulls++;
	const bytes = Buffer.allocUnsafe(12 + 8 * dimensions.length + 8 * cells.length - 4 * nulls);
	bytes.writeInt32BE(dimensions.length, 0);
	bytes.writeInt32BE(Number(nulls !== 0), 4);
	bytes.writeUInt32BE(type, 8);
	let offset = 12;
	for (let i = 0; i < dimensions.length; i++) {
		bytes.writeInt32BE(dimensions[i], offset);
		bytes.writeInt32BE(lower[i] ?? 1, offset + 4);
		offset += 8;
	}
	for (const cell of cells) {
		bytes.writeInt32BE(cell === null ? -1 : 4, offset);
		offset += 4;
		if (cell === null) continue;
		if (type === 23) bytes.writeInt32BE(Number(cell), offset);
		else bytes.writeFloatBE(Number(cell), offset);
		offset += 4;
	}
	return bytes;
}

function readBuffer(pointer: number, length: number): Buffer {
	return length ? Buffer.from(new Uint8Array(toArrayBuffer(pointer, 0, length))) : Buffer.alloc(0);
}
function raw(text: string, pointer: number, length: number, type: number, binary: boolean): Buffer {
	if (binary) {
		if (type === 17) return bytea(text);
		if (type === 16) return Buffer.of(Number(text === "t"));
		if (type === 23) { const out = Buffer.allocUnsafe(4); out.writeInt32BE(Number(text)); return out; }
		if (type === 700) { const out = Buffer.allocUnsafe(4); out.writeFloatBE(Number(text)); return out; }
		if (type === 701) { const out = Buffer.allocUnsafe(8); out.writeDoubleBE(Number(text)); return out; }
		const encoded = type === 1700 ? rawNumeric(text)
			: type === 1083 || type === 1114 || type === 1184 ? rawTime(text, type)
			: type === 1007 || type === 1021 ? rawArray(text, arrTypes[type])
			: undefined;
		if (encoded) return encoded;
	}
	return readBuffer(pointer, length);
}

type Statement = { name: string; types: number[]; used: boolean };
export class PostgresConnection implements Connection {
	#handle: Pointer;
	#idleWatcher?: ReturnType<typeof setInterval>;
	#lastDisconnect?: Error;
	#next = 0;
	#prepared = new Map<string, Statement>();
	constructor(readonly lib: Symbols<typeof libpqSymbols>, handle: number, readonly options: ServerOptions) { this.#handle = handle; }
	#current(): number {
		if (this.#handle === null) throw dbError("postgres", "CONNECTION_CLOSED", "Connection closed");
		return this.#handle;
	}
	close(): void {
		clearInterval(this.#idleWatcher);
		this.#idleWatcher = undefined;
		const handle = this.#handle;
		this.#handle = null;
		if (handle !== null) this.lib.PQfinish(handle);
	}
	usable(): boolean { return this.#handle !== null && this.lib.PQstatus(this.#handle) === 0; }
	disconnected(): Error | undefined { return this.#lastDisconnect; }
	onDisconnect(callback: (error: Error) => void): void {
		this.#idleWatcher = setInterval(() => {
			const handle = this.#handle;
			if (handle === null || this.lib.PQtransactionStatus(handle) === 1) return;
			if (this.lib.PQconsumeInput(handle) && this.lib.PQstatus(handle) === 0) return;
			const error = this.#connectionError();
			this.close();
			callback(error);
		}, 50);
		this.#idleWatcher.unref?.();
	}
	inTransaction(): boolean {
		const status = this.#handle === null ? 0 : this.lib.PQtransactionStatus(this.#handle);
		return status === 2 || status === 3;
	}
	#socket(event: number) { return waitSocket(this.lib.PQsocket(this.#current()), event, () => this.#handle !== null); }
	#connectionError(): Error {
		const handle = this.#current();
		const error = failure(this.lib, handle, false);
		if (this.lib.PQstatus(handle) !== 0) this.#lastDisconnect = error;
		return error;
	}
	#resultError(result: number): Error {
		const options: { code: string; [name: string]: string | undefined } = { code: "ERR_POSTGRES_SERVER_ERROR" };
		for (const key in errors) {
			const value = this.lib.PQresultErrorField(result, key.charCodeAt(0));
			if (value !== null) options[errors[key]] = value;
		}
		return new PostgresError(this.lib.PQresultErrorField(result, 77) || this.lib.PQresultErrorMessage(result)?.trim() || "PostgreSQL query failed", options);
	}
	#cancel(): void {
		if (this.#handle === null) return;
		const cancel = this.lib.PQgetCancel(this.#handle);
		if (cancel === null) return;
		try { const buffer = Buffer.alloc(256); this.lib.PQcancel(cancel, buffer, buffer.length); }
		finally { this.lib.PQfreeCancel(cancel); }
	}
	async #flush(): Promise<void> {
		for (;;) {
			const status = this.lib.PQflush(this.#current());
			if (status === 0) return;
			if (status < 0) throw this.#connectionError();
			await this.#socket(WRITE);
		}
	}
	async #nextResult(): Promise<Pointer> {
		for (;;) {
			const handle = this.#current();
			if (!this.lib.PQconsumeInput(handle)) throw this.#connectionError();
			if (!this.lib.PQisBusy(handle)) return this.lib.PQgetResult(handle);
			await this.#socket(READ);
		}
	}
	async #receive<T>(project: (result: number) => T, signal?: AbortSignal): Promise<T[]> {
		const cancel = () => this.#cancel();
		signal?.addEventListener("abort", cancel, { once: true });
		const responses: T[] = [];
		let error: unknown;
		try {
			await this.#flush();
			for (;;) {
				const result = await this.#nextResult();
				if (result === null) break;
				try {
					const status = this.lib.PQresultStatus(result);
					if (status === copyIn || status === copyOut || status === 8) {
						this.close();
						throw dbError("postgres", "COPY_NOT_SUPPORTED", "COPY queries require readable() or writable()");
					}
					if (status > 2) throw this.#resultError(result);
					if (error === undefined) responses.push(project(result));
				} catch (cause) { error ??= cause; }
				finally { this.lib.PQclear(result); }
				if (this.#handle === null) break;
			}
			if (error !== undefined) throw error;
			return responses;
		} finally { signal?.removeEventListener("abort", cancel); }
	}
	#result(result: number, text: string, types: number[], mode: Mode, binary: boolean): Results {
		const lib = this.lib;
		const rows = new Results();
		const count = lib.PQntuples(result), fields = lib.PQnfields(result);
		const names: string[] = [], columns: { name: string; table: number; number: number; type: number }[] = [];
		const rename = this.options.transform?.column.from;
		for (let col = 0; col < fields; col++) {
			let name = lib.PQfname(result, col) ?? "";
			if (rename) name = String(rename(name));
			names.push(name);
			columns.push({ name, table: lib.PQftable(result, col), number: lib.PQftablecol(result, col), type: lib.PQftype(result, col) });
		}
		const bigint = !!this.options.bigint;
		for (let row = 0; row < count; row++) {
			const values: unknown[] = [];
			for (let col = 0; col < fields; col++) {
				if (lib.PQgetisnull(result, row, col)) { values.push(null); continue; }
				const value = lib.PQgetvalue(result, row, col);
				const length = lib.PQgetlength(result, row, col);
				if (value === null) { values.push(null); continue; }
				const type = columns[col].type;
				if (mode === "raw" && !binary) values.push(readBuffer(value, length));
				else {
					const datum = length ? String(CString(value, 0, length)) : "";
					values.push(mode === "raw" ? raw(datum, value, length, type, binary) : decode(datum, type, bigint, binary));
				}
			}
			rows.push(mode === "objects" ? makeRow(names, values) : values);
		}
		const tag = lib.PQcmdStatus(result) || "";
		const command = counted.exec(tag)?.[0] ?? tag;
		rows.command = command || null;
		rows.count = Number(lib.PQcmdTuples(result)) || count;
		rows.affectedRows = writes.test(command) ? rows.count : 0;
		rows.statement = { string: text, types, columns };
		return rows;
	}
	async query(text: string, values: Bindings, mode: Mode, simple: boolean, signal?: AbortSignal): Promise<QueryResult> {
		if (text.includes("\0")) throw invalidArgValue("query", text, "must not contain null bytes");
		if (!Array.isArray(values)) throw invalidArgType("values", "Array", values);
		if (signal?.aborted) throw signal.reason;
		const lib = this.lib;
		let types: number[] = [];
		let binary = false;
		if (simple) {
			if (!lib.PQsendQuery(this.#current(), text)) throw this.#connectionError();
		} else {
			let statement = this.#prepared.get(text);
			if (!statement) {
				const name = this.options.prepare ? `x2_${++this.#next}` : "";
				if (!lib.PQsendPrepare(this.#current(), name, text, 0, null)) throw this.#connectionError();
				await this.#receive(() => undefined, signal);
				if (signal?.aborted) throw signal.reason;
				if (!lib.PQsendDescribePrepared(this.#current(), name)) throw this.#connectionError();
				const described = await this.#receive(result => {
					const count = lib.PQnparams(result);
					const types: number[] = [];
					for (let i = 0; i < count; i++) types.push(lib.PQparamtype(result, i));
					return types;
				}, signal);
				statement = { name, types: described[0], used: false };
				if (name) this.#prepared.set(text, statement);
			}
			if (signal?.aborted) throw signal.reason;
			types = statement.types;
			if (values.length !== types.length) throw dbError("postgres", "INVALID_QUERY_BINDING", `PostgreSQL query expected ${types.length} values, received ${values.length}`);
			const params = values.length ? strings(values.map((value, i) => encode(value, types[i], this.options.prepare))) : null;
			binary = this.options.prepare && (statement.used || types.length > 0);
			if (!lib.PQsendQueryPrepared(this.#current(), statement.name, values.length, params, null, null, 0)) throw this.#connectionError();
			statement.used = true;
		}
		const result = await this.#receive(handle => this.#result(handle, text, types, mode, binary), signal);
		return result.length === 1 ? result[0] : result;
	}
	async copy(text: string, sink: CopyJob, signal: AbortSignal): Promise<QueryResult> {
		if (text.includes("\0")) throw invalidArgValue("query", text, "must not contain null bytes");
		if (signal.aborted) throw signal.reason;
		if (!this.lib.PQsendQuery(this.#current(), text)) throw this.#connectionError();
		await this.#flush();
		const result = await this.#nextResult();
		if (result === null) throw this.#connectionError();
		const mode = this.lib.PQresultStatus(result);
		try {
			if (mode > 2 && mode !== copyIn && mode !== copyOut) throw this.#resultError(result);
		} finally { this.lib.PQclear(result); }
		if (mode !== (sink.writable ? copyIn : copyOut)) {
			if (mode === copyIn || mode === copyOut) this.close();
			else await this.#receive(() => undefined, signal);
			const method = sink.writable ? "writable()" : "readable()";
			throw dbError("postgres", "COPY_NOT_SUPPORTED", `${method} needs a COPY ... ${sink.writable ? "FROM STDIN" : "TO STDOUT"} statement`);
		}
		const cancel = () => this.#cancel();
		signal.addEventListener("abort", cancel, { once: true });
		try {
			if (sink.writable) await sink.stream(this, signal);
			else await this.#copyOut(sink, signal);
			const results = await this.#receive(handle => this.#result(handle, text, [], "objects", false));
			return results.length === 1 ? results[0] : results;
		} catch (error) {
			if (this.#handle !== null && this.lib.PQtransactionStatus(this.#handle) === 1) this.close();
			throw error;
		} finally { signal.removeEventListener("abort", cancel); }
	}
	async #copyOut(sink: CopyOutput, signal: AbortSignal): Promise<void> {
		const output = new BigUint64Array(1);
		for (;;) {
			const handle = this.#current();
			if (!this.lib.PQconsumeInput(handle)) throw this.#connectionError();
			const size = this.lib.PQgetCopyData(handle, output, 1);
			if (size === -1) return;
			if (size < -1) throw this.#connectionError();
			if (size === 0) { await this.#socket(READ); continue; }
			const pointer = Number(output[0]);
			let buffer: Buffer;
			try { buffer = readBuffer(pointer, size); }
			finally { this.lib.PQfreemem(pointer); }
			if (!signal.aborted) {
				const pushed = sink.push(buffer);
				if (pushed) {
					const wait = Promise.withResolvers<void>();
					signal.addEventListener("abort", wait.resolve, { once: true });
					try { await Promise.race([pushed, wait.promise]); }
					finally { signal.removeEventListener("abort", wait.resolve); }
				}
			}
		}
	}
	async writeCopy(chunk: CopyChunk): Promise<void> {
		const buffer = typeof chunk === "string" ? Buffer.from(chunk) : bytes(chunk);
		if (!buffer) throw invalidArgType("chunk", ["string", "ArrayBuffer", "ArrayBufferView"], chunk);
		if (!buffer.length) return;
		for (;;) {
			const sent = this.lib.PQputCopyData(this.#current(), buffer, buffer.length);
			if (sent < 0) throw this.#connectionError();
			await this.#flush();
			if (sent) return;
		}
	}
	async endCopy(message: string | null): Promise<void> {
		for (;;) {
			const sent = this.lib.PQputCopyEnd(this.#current(), message);
			if (sent < 0) throw this.#connectionError();
			await this.#flush();
			if (sent) return;
		}
	}
	notifications(callback: (channel: string, message: string) => void): void {
		const handle = this.#current();
		if (!this.lib.PQconsumeInput(handle)) throw this.#connectionError();
		for (;;) {
			const notification = this.lib.PQnotifies(handle);
			if (notification === null) return;
			let channel: string, message: string;
			try {
				channel = String(CString(read.ptr(notification, 0)));
				message = String(CString(read.ptr(notification, 16)));
			} finally { this.lib.PQfreemem(notification); }
			callback(channel, message);
		}
	}
}

type CopyChunk = string | ArrayBufferView | ArrayBuffer;
type CopyOutput = { writable: false; push(chunk: Uint8Array): Promise<void> | void };
type CopyInput = { writable: true; stream(connection: PostgresConnection, signal: AbortSignal): Promise<void> };
type CopyJob = CopyOutput | CopyInput;
type WithConnection = (job: (connection: Connection) => Promise<QueryResult>) => Promise<QueryResult>;
export function postgresCopy(query: Query, writable: boolean, connection: WithConnection): ReadableStream<Uint8Array> | WritableStream<CopyChunk> {
	const start = (job: CopyJob): void => {
		Query.route(query, (text, values, _, _simple, signal) => {
			if (!Array.isArray(values) || values.length) throw dbError("postgres", "COPY_NOT_SUPPORTED", "COPY queries do not support parameters");
			return connection(conn => {
				if (!(conn instanceof PostgresConnection)) throw dbError("postgres", "COPY_NOT_SUPPORTED", "COPY requires PostgreSQL");
				return conn.copy(text, job, signal);
			});
		});
		query.execute();
	};
	if (!writable) {
		let wake: (() => void) | undefined;
		let cancelled = false;
		return new ReadableStream<Uint8Array>({
			start(controller) {
				start({ writable: false, push(chunk) {
					if (cancelled) return;
					controller.enqueue(chunk);
					if ((controller.desiredSize ?? 0) > 0) return;
					const gate = Promise.withResolvers<void>();
					wake = gate.resolve;
					return gate.promise;
				} });
				query.then(() => { if (!cancelled) controller.close(); }, error => { if (!cancelled) controller.error(error); });
			},
			pull() { wake?.(); wake = undefined; },
			cancel() { cancelled = true; query.cancel(); wake?.(); wake = undefined; },
		}, { highWaterMark: 64 * 1024, size: chunk => chunk.byteLength });
	}
	const ready = Promise.withResolvers<PostgresConnection>();
	const finished = Promise.withResolvers<void>();
	return new WritableStream<CopyChunk>({
		start(controller) {
			start({ writable: true, async stream(conn, signal) {
				ready.resolve(conn);
				const abort = () => { void conn.endCopy("Query cancelled").then(finished.resolve, finished.reject); };
				if (signal.aborted) abort();
				else signal.addEventListener("abort", abort, { once: true });
				try { await finished.promise; }
				finally { signal.removeEventListener("abort", abort); }
			} });
			query.catch(error => { ready.reject(error); controller.error(error); });
			return ready.promise.then(() => undefined);
		},
		async write(chunk) {
			const conn = await ready.promise;
			try { await conn.writeCopy(chunk); }
			catch (error) { finished.reject(error); throw error; }
		},
		async close() {
			const conn = await ready.promise;
			try { await conn.endCopy(null); finished.resolve(); }
			catch (error) { finished.reject(error); throw error; }
			await query;
		},
		async abort(reason) {
			const conn = await ready.promise;
			try { await conn.endCopy(String(reason ?? "aborted")); finished.resolve(); }
			catch (error) { finished.reject(error); }
			await query.catch(() => {});
		},
	});
}

type Registration = { notify: (payload: string) => void; ready?: () => void };
export type ListenSubscription = { channel: string; unlisten(): Promise<void>; [Symbol.asyncDispose](): Promise<void> };
const channelName = (name: string) => '"' + name.replaceAll('"', '""') + '"';
function invoke(fn: (payload: string) => void, payload: string): void {
	try { fn(payload); } catch (error) { queueMicrotask(() => { throw error; }); }
}
export class PostgresListener {
	#channels = new Map<string, Set<Registration>>();
	#connection?: PostgresConnection;
	#timer?: ReturnType<typeof setTimeout>;
	#closed = false;
	#lifetime = new AbortController();
	#queue = Promise.resolve();
	#delay = 250;
	constructor(readonly options: ServerOptions) {}
	#queueJob<T>(job: () => Promise<T>): Promise<T> {
		const next = this.#queue.then(job);
		this.#queue = next.then(() => {}, () => {});
		return next;
	}
	async #connect(): Promise<PostgresConnection> {
		if (this.#closed) throw dbError("postgres", "CONNECTION_CLOSED", "Connection closed");
		if (this.#connection) return this.#connection;
		const connection = await openPostgres(this.options, this.#lifetime.signal);
		if (this.#closed || !this.#channels.size) {
			connection.close();
			throw dbError("postgres", "CONNECTION_CLOSED", "Connection closed");
		}
		try {
			for (const [channel, registrations] of this.#channels) {
				await connection.query(`LISTEN ${channelName(channel)}`, [], "objects", true);
				for (const registration of registrations) if (registration.ready) invoke(registration.ready, "");
			}
		} catch (error) { connection.close(); throw error; }
		this.#connection = connection;
		this.#delay = 250;
		this.#schedule(10);
		return connection;
	}
	#schedule(delay: number): void {
		clearTimeout(this.#timer);
		if (this.#closed || !this.#channels.size) return;
		this.#timer = setTimeout(() => {
			void this.#queueJob(async () => {
				const connection = await this.#connect();
				connection.notifications((channel, payload) => {
					const registrations = this.#channels.get(channel);
					if (registrations) for (const { notify } of [...registrations]) invoke(notify, payload);
				});
			}).then(() => this.#schedule(10), () => {
				this.#connection?.close();
				this.#connection = undefined;
				const delay = this.#delay;
				this.#delay = Math.min(2 * delay, 30_000);
				this.#schedule(delay);
			});
		}, delay);
	}
	async listen(channel: string, notify: (payload: string) => void, ready?: () => void): Promise<ListenSubscription> {
		const registration = { notify, ready };
		await this.#queueJob(async () => {
			let members = this.#channels.get(channel);
			const first = !members;
			if (!members) this.#channels.set(channel, members = new Set());
			members.add(registration);
			try {
				if (this.#connection) {
					if (first) await this.#connection.query(`LISTEN ${channelName(channel)}`, [], "objects", true);
					if (ready) invoke(ready, "");
				} else await this.#connect();
			} catch (error) {
				members.delete(registration);
				if (!members.size) this.#channels.delete(channel);
				throw error;
			}
		});
		const unlisten = () => this.#queueJob(async () => {
			const members = this.#channels.get(channel);
			if (!members?.delete(registration) || members.size) return;
			this.#channels.delete(channel);
			if (!this.#channels.size) {
				clearTimeout(this.#timer);
				this.#connection?.close();
				this.#connection = undefined;
			} else if (this.#connection) await this.#connection.query(`UNLISTEN ${channelName(channel)}`, [], "objects", true);
		});
		return { channel, unlisten, [Symbol.asyncDispose]: unlisten };
	}
	close(): void {
		this.#closed = true;
		this.#lifetime.abort(dbError("postgres", "CONNECTION_CLOSED", "Connection closed"));
		clearTimeout(this.#timer);
		this.#channels.clear();
		this.#connection?.close();
		this.#connection = undefined;
	}
}
