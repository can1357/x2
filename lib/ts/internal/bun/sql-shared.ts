import { invalidArgType, invalidArgValue } from "internal:errors";
import { ObjectAssign, ObjectDefineProperty } from "internal:primordials";

export type Adapter = "sqlite" | "postgres" | "mysql" | "mariadb";
export type Mode = "objects" | "values" | "raw";
export type Bindings = unknown[] | Record<string, unknown>;
export type Rename = (name: string) => string;
export type Transform = { undefined?: unknown; column: { from?: Rename; to?: Rename } };
export type TransformInput = { column?: Rename | { from?: Rename; to?: Rename }; undefined?: unknown };
export type Connection = {
	query(text: string, values: Bindings, mode: Mode, simple: boolean, signal?: AbortSignal): Results | Results[] | Promise<Results | Results[]>;
	close(): void;
	usable?(): boolean;
	disconnected?(): Error | undefined;
	onDisconnect?(callback: (error: Error) => void): void;
	inTransaction?(): boolean;
};

export class SQLError extends Error {
	constructor(message: string) { super(message); this.name = "SQLError"; }
}
export class SQLiteError extends SQLError {
	declare code: string;
	declare errno: number;
	declare byteOffset?: number;
	constructor(message: string, { code, errno, byteOffset }: { code: string; errno: number; byteOffset?: number }) {
		super(message); this.name = "SQLiteError"; this.code = code; this.errno = errno;
		if (byteOffset !== undefined) this.byteOffset = byteOffset;
	}
}
export class PostgresError extends SQLError {
	declare code: string;
	declare errno?: string;
	constructor(message: string, options: { code: string; [name: string]: string | undefined }) {
		super(message); this.name = "PostgresError"; this.code = options.code; Object.assign(this, options);
	}
}
export class MySQLError extends SQLError {
	declare code: string;
	declare errno?: number;
	declare sqlState?: string;
	constructor(message: string, { code, errno, sqlState }: { code: string; errno?: number; sqlState?: string }) {
		super(message); this.name = "MySQLError"; this.code = code;
		if (errno !== undefined) this.errno = errno;
		if (sqlState !== undefined) this.sqlState = sqlState;
	}
}
export function dbError(adapter: Adapter, code: string, message: string): SQLError {
	if (adapter === "sqlite") return new SQLiteError(message, { code: `ERR_SQLITE_${code}`, errno: 0 });
	if (adapter === "postgres") return new PostgresError(message, { code: `ERR_POSTGRES_${code}` });
	return new MySQLError(message, { code: `ERR_MYSQL_${code}` });
}

export type Description = { string: string; types: number[]; columns: object[] };
export class Results extends Array<unknown> {
	static get [Symbol.species]() { return Array; }
	count: number | null = null;
	command: string | null = null;
	lastInsertRowid: number | bigint | string | null = null;
	affectedRows: number | bigint | null = null;
	#statement: Description | null = null;
	get statement() { return this.#statement; }
	set statement(value: Description | null) { this.#statement = value; }
	get columns() { return this.statement?.columns ?? null; }
	static isResult(value: unknown[]) { return #statement in value; }
}
ObjectDefineProperty(Results, "name", { value: "SQLResultArray" });
ObjectDefineProperty(Results, Symbol.toStringTag, { value: "SQLResults", writable: true, enumerable: true, configurable: true });

const leadingKeyword = /^[\s(;]*(?:(?:--[^\n]*\n|\/\*[^*]*\*+(?:[^/*][^*]*\*+)*\/)[\s(;]*)*([a-z]+)/i;
export function firstKeyword(sql: string): string { return leadingKeyword.exec(sql)?.[1].toUpperCase() ?? ""; }
export const transactionStart = /^\s*(?:(?:--[^\n]*\n|\/\*[^*]*\*+(?:[^/*][^*]*\*+)*\/)\s*)*(?:begin|start\s+transaction)\b/i;

function capitalizeAfterUnderscore(name: string, initial: string): string {
	for (let i = 1; i < name.length; i++) {
		const char = name[i];
		initial += char === "_" && i + 1 < name.length ? name[++i].toUpperCase() : char;
	}
	return initial;
}
function toCamel(name: string): string { return capitalizeAfterUnderscore(name, name.slice(0, 1)); }
function toPascal(name: string): string { return capitalizeAfterUnderscore(name, name.slice(0, 1).toUpperCase()); }
function toKebab(name: string): string { return name.replaceAll("_", "-"); }
function fromCamel(name: string): string { return name.replace(/[A-Z]/g, "_$&").toLowerCase(); }
function fromPascal(name: string): string { return (name.slice(0, 1) + name.slice(1).replace(/[A-Z]/g, "_$&")).toLowerCase(); }
function fromKebab(name: string): string { return name.replaceAll("-", "_"); }
export const transforms = {
	camel: { column: { from: toCamel, to: fromCamel } },
	pascal: { column: { from: toPascal, to: fromPascal } },
	kebab: { column: { from: toKebab, to: fromKebab } },
	toCamel: ObjectAssign(toCamel, { column: { from: toCamel } }),
	toPascal: ObjectAssign(toPascal, { column: { from: toPascal } }),
	toKebab: ObjectAssign(toKebab, { column: { from: toKebab } }),
	fromCamel: ObjectAssign(fromCamel, { column: { to: fromCamel } }),
	fromPascal: ObjectAssign(fromPascal, { column: { to: fromPascal } }),
	fromKebab: ObjectAssign(fromKebab, { column: { to: fromKebab } }),
};

export function parseTransform(value: TransformInput): Transform {
	if ((typeof value !== "object" && typeof value !== "function") || (typeof value === "function" && value.column === undefined)) {
		throw invalidArgType("transform", "object", value);
	}
	const column = value.column;
	const from = typeof column === "function" ? column : column?.from;
	const to = typeof column === "function" ? undefined : column?.to;
	if (column != null && typeof column !== "object" && typeof column !== "function") throw invalidArgType("transform.column", ["function", "object"], column);
	if (from != null && typeof from !== "function") throw invalidArgType("transform.column.from", "function", from);
	if (to != null && typeof to !== "function") throw invalidArgType("transform.column.to", "function", to);
	return { undefined: value.undefined, column: { from: from ?? undefined, to: to ?? undefined } };
}

export function identifier(adapter: Adapter, name: string, rename?: Rename): string {
	name = String(rename === undefined ? name : rename(name));
	if (name.includes("\0")) throw invalidArgValue("name", name, "must not contain null bytes");
	const quote = adapter === "mysql" || adapter === "mariadb" ? "`" : '"';
	return quote + name.replaceAll(quote, quote + quote).replaceAll(".", quote + "." + quote) + quote;
}

export function makeRow(names: string[], values: unknown[]): Record<string, unknown> {
	const row: Record<string, unknown> = {};
	for (let i = 0; i < names.length; i++) Object.defineProperty(row, names[i], { value: values[i], enumerable: true, configurable: true, writable: true });
	return row;
}

export function notifyCallback(callback: ((error: Error | null) => void) | undefined, error: Error | null): void {
	if (!callback) return;
	try { callback(error); } catch (cause) { queueMicrotask(() => { throw cause; }); }
}
