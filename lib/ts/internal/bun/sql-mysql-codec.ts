import { Buffer } from "node:buffer";
import { invalidArgType, invalidArgValue, outOfRange } from "internal:errors";
import type { Mode } from "internal:bun/sql-shared";
import { EMPTY, Packet, lengthBytes, mysqlError, writeLength } from "internal:bun/sql-mysql-wire";

export const NULL = 6;
const TINY = 1, SHORT = 2, LONG = 3, FLOAT = 4, DOUBLE = 5;
const TIMESTAMP = 7, LONGLONG = 8, INT24 = 9, DATE = 10, TIME = 11, DATETIME = 12, YEAR = 13, NEWDATE = 14;
const VARCHAR = 15, BIT = 16, JSON_TYPE = 245;
const TINY_BLOB = 249, MEDIUM_BLOB = 250, LONG_BLOB = 251, BLOB = 252, VAR_STRING = 253, STRING = 254, GEOMETRY = 255;
const MIN_I64 = -(1n << 63n), MAX_I64 = (1n << 63n) - 1n, MAX_U64 = (1n << 64n) - 1n;
const UNSIGNED = 32;
const BINARY_CHARSET = 63;

export type Column = { name: string; type: number; table: string; length: number; flags: number; charset: number; decimals: number };

export function readColumn(bytes: Buffer, extended: boolean): Column {
	const input = new Packet(bytes);
	input.lenBytes(); // catalog
	input.lenBytes(); // schema
	const table = input.lenBytes().toString();
	input.lenBytes(); // original table
	const name = input.lenBytes().toString();
	input.lenBytes(); // original name
	let json = false;
	if (extended) {
		const extra = new Packet(input.lenBytes());
		while (extra.remaining) {
			const tag = extra.u8();
			const value = extra.lenBytes();
			if (tag === 1 && value.toString() === "json") json = true;
		}
	}
	const fixedLength = Number(input.lenInt());
	const fixed = new Packet(input.take(fixedLength));
	const charset = fixed.u16();
	const length = fixed.u32();
	let type = fixed.u8();
	if (type > BIT && type < JSON_TYPE) throw mysqlError("UNSUPPORTED_COLUMN_TYPE", `Unsupported MySQL column type: ${type}`);
	if (json && (type === VARCHAR || (type >= TINY_BLOB && type <= STRING))) type = JSON_TYPE;
	const flags = fixed.u16();
	const decimals = fixed.u8();
	return { name, type, table, length, flags, charset, decimals };
}

type BinarySource = ArrayBufferLike | ArrayBufferView;
type Param = { type: number; size: number; value?: number | bigint | BinarySource; unsigned?: boolean };
function stringParam(type: number, bytes: Buffer): Param {
	return { type, value: bytes, size: lengthBytes(bytes.length) + bytes.length };
}
function param(value: unknown): Param {
	if (value == null) return { type: NULL, size: 0 };
	if (typeof value === "boolean") return { type: TINY, value: Number(value), size: 1 };
	if (typeof value === "number") {
		if (!Number.isSafeInteger(value) || Object.is(value, -0)) return { type: DOUBLE, value, size: 8 };
		if (value >= -0x80000000 && value <= 0x7fffffff) return { type: LONG, value, size: 4 };
		if (value >= 0 && value <= 0xffffffff) return { type: LONG, value, size: 4, unsigned: true };
		return { type: LONGLONG, value: BigInt(value), size: 8 };
	}
	if (typeof value === "bigint") {
		if (value < MIN_I64 || value > MAX_U64) throw outOfRange("value", `>= ${MIN_I64} and <= ${MAX_U64}`, value);
		return { type: LONGLONG, value, size: 8, unsigned: value > MAX_I64 };
	}
	if (typeof value === "string") return stringParam(STRING, Buffer.from(value));
	if (value instanceof Date) {
		const year = Date.prototype.getUTCFullYear.call(value);
		if (Number.isNaN(year)) throw invalidArgValue("value", value, "cannot be an Invalid Date");
		if (year < 0 || year > 9999) throw outOfRange("year", ">= 0 and <= 9999", year);
		const time = Date.prototype.getTime.call(value);
		return { type: DATETIME, value: time, size: time % 1000 ? 12 : 8 };
	}
	if (ArrayBuffer.isView(value) || value instanceof ArrayBuffer ||
		(typeof SharedArrayBuffer !== "undefined" && value instanceof SharedArrayBuffer)) {
		return { type: BLOB, size: 0, value };
	}
	if (typeof value === "object" && (Array.isArray(value) || Object.prototype.toString.call(value) === "[object Object]")) {
		const json = JSON.stringify(value);
		if (json !== undefined) return stringParam(STRING, Buffer.from(json));
	}
	throw invalidArgType("value", "SQL parameter", value);
}

function currentBytes(source: BinarySource): Buffer {
	if (ArrayBuffer.isView(source)) {
		let length: number;
		try { length = source.byteLength; }
		catch (error) {
			// Out-of-bounds or detached DataViews throw on byteLength.
			if (source instanceof DataView && error instanceof TypeError) return EMPTY;
			throw error;
		}
		return length ? Buffer.from(source.buffer, source.byteOffset, length) : EMPTY;
	}
	return source.byteLength ? Buffer.from(source) : EMPTY;
}

export function executePacket(values: unknown[], count: number) {
	const bitmapSize = Math.ceil(count / 8);
	const typeOffset = 10 + bitmapSize;
	const headerSize = count ? typeOffset + count * 2 : 9;
	const parameters: Param[] = new Array(count);
	for (let i = 0; i < count; i++) parameters[i] = param(values[i]);
	let size = headerSize;
	// A later JSON parameter may transfer or resize an earlier binary
	// parameter's buffer. Inspect the original view after all JS coercions.
	for (const item of parameters) {
		if (item.type === BLOB) {
			const bytes = currentBytes(item.value as BinarySource);
			item.value = bytes;
			item.size = lengthBytes(bytes.length) + bytes.length;
		}
		size += item.size;
	}
	const out = Buffer.allocUnsafe(size);
	// The statement ID is filled once the server acknowledges COM_STMT_PREPARE.
	out[4] = 0; // CURSOR_TYPE_NO_CURSOR
	out.writeUInt32LE(1, 5);
	if (!count) return { payload: out, types: EMPTY };
	out.fill(0, 9, 9 + bitmapSize);
	out[9 + bitmapSize] = 1; // new-params-bound: each execute carries its actual JS parameter types
	let payload = headerSize;
	for (let i = 0, at = typeOffset; i < parameters.length; i++, at += 2) {
		const { type, size, value, unsigned } = parameters[i];
		out[at] = type;
		out[at + 1] = unsigned ? 0x80 : 0;
		switch (type) {
			case NULL: out[9 + (i >> 3)] |= 1 << (i & 7); break;
			case TINY: out[payload] = value as number; break;
			case LONG:
				if (unsigned) out.writeUInt32LE(value as number, payload);
				else out.writeInt32LE(value as number, payload);
				break;
			case LONGLONG:
				if (unsigned) out.writeBigUInt64LE(value as bigint, payload);
				else out.writeBigInt64LE(value as bigint, payload);
				break;
			case DOUBLE: out.writeDoubleLE(value as number, payload); break;
			case DATETIME: {
				const date = new Date(value as number);
				out[payload] = size - 1;
				out.writeUInt16LE(date.getUTCFullYear(), payload + 1);
				out[payload + 3] = date.getUTCMonth() + 1;
				out[payload + 4] = date.getUTCDate();
				out[payload + 5] = date.getUTCHours();
				out[payload + 6] = date.getUTCMinutes();
				out[payload + 7] = date.getUTCSeconds();
				if (size === 12) out.writeUInt32LE(date.getUTCMilliseconds() * 1000, payload + 8);
				break;
			}
			default: {
				const bytes = value as Buffer;
				if (size !== lengthBytes(bytes.length) + bytes.length) throw invalidArgValue("value", bytes, "has a detached or resized ArrayBuffer");
				bytes.copy(out, writeLength(out, bytes.length, payload));
			}
		}
		payload += size;
	}
	return { payload: out, types: out.subarray(typeOffset, headerSize) };
}

function largeInteger(value: bigint, unsigned: boolean, bigint: boolean): number | bigint | string {
	if (value >= -0x80000000n && value <= (unsigned ? 0xffffffffn : 0x7fffffffn)) return Number(value);
	return bigint ? value : String(value);
}

function temporal(bytes: Buffer, column: Column, raw: boolean): unknown {
	const size = bytes.length;
	if (column.type === TIME) {
		if (size !== 0 && size !== 8 && size !== 12) throw mysqlError("INVALID_BINARY_VALUE", "Invalid MySQL TIME length");
		if (raw) return bytes;
		const hours = size ? bytes.readUInt32LE(1) * 24 + bytes[5] : 0;
		const micros = size === 12 ? bytes.readUInt32LE(8) : 0;
		if (micros >= 1_000_000) throw mysqlError("INVALID_BINARY_VALUE", "Invalid fraction in MySQL TIME");
		const precision = Math.min(column.decimals, 6);
		const fraction = precision ? "." + String(micros).padStart(6, "0").slice(0, precision) : "";
		return `${bytes[0] ? "-" : ""}${String(hours).padStart(2, "0")}:${String(size ? bytes[6] : 0).padStart(2, "0")}:${String(size ? bytes[7] : 0).padStart(2, "0")}${fraction}`;
	}
	if (size !== 0 && size !== 4 && size !== 7 && size !== 11) throw mysqlError("INVALID_BINARY_VALUE", "Invalid MySQL date length");
	if (raw) return bytes;
	if (!size || !bytes[2] || bytes[2] > 12 || !bytes[3]) return new Date(NaN);
	const date = new Date(0);
	date.setUTCFullYear(bytes.readUInt16LE(), bytes[2] - 1, bytes[3]);
	if (date.getUTCDate() !== bytes[3]) return new Date(NaN);
	if (size >= 7) {
		const micros = size === 11 ? bytes.readUInt32LE(7) : 0;
		if (bytes[4] > 23 || bytes[5] > 59 || bytes[6] > 59 || micros >= 1_000_000) return new Date(NaN);
		date.setUTCHours(bytes[4], bytes[5], bytes[6], Math.floor(micros / 1000));
	}
	return date;
}

function variable(bytes: Buffer, column: Column, raw: boolean): unknown {
	if (raw) return bytes;
	switch (column.type) {
		case JSON_TYPE: return JSON.parse(bytes.toString());
		case BIT: return column.length === 1 ? bytes[0] === 1 : bytes;
		case GEOMETRY: return bytes;
		case VARCHAR: case TINY_BLOB: case MEDIUM_BLOB: case LONG_BLOB: case BLOB: case VAR_STRING: case STRING:
			if ((column.flags & 128) && column.charset === BINARY_CHARSET) return bytes;
	}
	return bytes.toString();
}

function binaryCell(input: Packet, column: Column, raw: boolean, bigint: boolean): unknown {
	const unsigned = !!(column.flags & UNSIGNED);
	let bytes: Buffer;
	switch (column.type) {
		case NULL: return null;
		case TINY: bytes = input.take(1); return raw ? bytes : unsigned ? bytes[0] : bytes.readInt8();
		case SHORT: case YEAR:
			bytes = input.take(2); return raw ? bytes : unsigned || column.type === YEAR ? bytes.readUInt16LE() : bytes.readInt16LE();
		case INT24:
			bytes = input.take(4); return raw ? bytes.subarray(0, 3) : unsigned ? bytes.readUIntLE(0, 3) : bytes.readIntLE(0, 3);
		case LONG: bytes = input.take(4); return raw ? bytes : unsigned ? bytes.readUInt32LE() : bytes.readInt32LE();
		case LONGLONG:
			bytes = input.take(8);
			return raw ? bytes : largeInteger(unsigned ? bytes.readBigUInt64LE() : bytes.readBigInt64LE(), unsigned, bigint);
		case FLOAT: bytes = input.take(4); return raw ? bytes : bytes.readFloatLE();
		case DOUBLE: bytes = input.take(8); return raw ? bytes : bytes.readDoubleLE();
		case TIME: case TIMESTAMP: case DATE: case DATETIME: case NEWDATE:
			return temporal(input.take(input.u8()), column, raw);
		default: return variable(input.lenBytes(), column, raw);
	}
}

function textCell(input: Packet, column: Column, raw: boolean, bigint: boolean): unknown {
	const first = input.u8();
	if (first === 0xfb) return null;
	const bytes = input.lenBytes(first);
	if (raw) return bytes;
	switch (column.type) {
		case NULL: return null;
		case TINY: case SHORT: case LONG: case FLOAT: case DOUBLE: case INT24: case YEAR: return Number(bytes.toString());
		case LONGLONG: return largeInteger(BigInt(bytes.toString()), !!(column.flags & UNSIGNED), bigint);
		case DATE: case TIMESTAMP: case DATETIME: case NEWDATE: {
			const stamp = bytes.toString();
			const date = new Date(stamp.length === 10 ? `${stamp}T00:00:00.000Z` : `${stamp.replace(" ", "T")}Z`);
			return date.getUTCDate() === Number(stamp.slice(8, 10)) ? date : new Date(NaN);
		}
		default: return variable(bytes, column, false);
	}
}

export function readRow(bytes: Buffer, columns: Column[], binary: boolean, mode: Mode, bigint: boolean, names?: (string | undefined)[]): unknown[] | Record<string, unknown> {
	const input = new Packet(bytes);
	let bitmap = EMPTY;
	if (binary) {
		if (input.u8() !== 0) throw mysqlError("INVALID_RESULT_ROW", "Invalid MySQL binary result row");
		bitmap = input.take((columns.length + 9) >> 3);
	}
	const raw = mode === "raw";
	const row: Record<string, unknown> | undefined = names && {};
	const values = names ? undefined : new Array<unknown>(columns.length);
	for (let i = 0; i < columns.length; i++) {
		const bit = i + 2;
		const cell = binary ? (bitmap[bit >> 3] & (1 << (bit & 7)) ? null : binaryCell(input, columns[i], raw, bigint))
			: textCell(input, columns[i], raw, bigint);
		const name = names?.[i];
		if (!values && name === undefined) continue;
		// A Buffer may outlive the packet; don't expose the rest of its backing storage.
		const value = cell instanceof Buffer ? Buffer.from(cell) : cell;
		if (values) values[i] = value;
		else Object.defineProperty(row!, name!, { value, enumerable: true, configurable: true, writable: true });
	}
	if (input.remaining) throw mysqlError("INVALID_RESULT_ROW", "Extra bytes in MySQL result row");
	return values ?? row!;
}
