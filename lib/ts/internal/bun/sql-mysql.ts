import { Buffer } from "node:buffer";
import { createConnection } from "node:net";
import { invalidArgType } from "internal:errors";
import { MySQLError, Results } from "internal:bun/sql-shared";
import type { Bindings, Connection, Mode } from "internal:bun/sql-shared";
import type { ServerOptions } from "internal:bun/sql-options";
import { authenticate } from "internal:bun/sql-mysql-auth";
import type { Negotiated } from "internal:bun/sql-mysql-auth";
import { NULL, executePacket, readColumn, readRow } from "internal:bun/sql-mysql-codec";
import type { Column } from "internal:bun/sql-mysql-codec";
import { EMPTY, MAX_FRAME, Packet, Wire, mysqlError, serverError } from "internal:bun/sql-mysql-wire";

const COM_QUERY = 3, COM_STMT_PREPARE = 0x16, COM_STMT_EXECUTE = 0x17, COM_STMT_CLOSE = 0x19;
const IN_TRANSACTION = 1, MORE_RESULTS = 8;
const MAX_STATEMENTS = 256;
const SETUP = "SET time_zone = '+00:00'";

type Statement = { id: number; text: string; paramCount: number; types: number[]; bindings: Buffer };
type Outcome = { status: number; affected: number; inserted: number | bigint | string };

function success(data: Buffer, bigint: boolean): Outcome {
	const input = new Packet(data);
	input.skip(1);
	const affected = Number(input.lenInt());
	const lastId = input.lenInt();
	const inserted = lastId <= Number.MAX_SAFE_INTEGER ? Number(lastId) : bigint ? lastId : String(lastId);
	const status = input.u16();
	input.skip(2); // warning count
	return { status, affected, inserted };
}

function legacyEOF(data: Buffer): number {
	if (data[0] !== 0xfe || data.length !== 5) throw mysqlError("INVALID_EOF_PACKET", "Invalid MySQL EOF packet");
	return data.readUInt16LE(3);
}

class MySQLConnection implements Connection {
	#statements = new Map<string, Set<Statement>>();
	#recent = new Set<Statement>();
	#tail: Promise<void> = Promise.resolve();
	#active = false;
	#status = 0;
	constructor(readonly wire: Wire, readonly options: ServerOptions, readonly negotiated: Negotiated) {}

	usable(): boolean { return !this.wire.failure; }
	disconnected(): Error | undefined { return this.wire.failure; }
	onDisconnect(callback: (error: Error) => void): void { this.wire.onDisconnect(callback); }
	inTransaction(): boolean { return !!(this.#status & IN_TRANSACTION); }
	close(): void {
		this.wire.onDisconnect(undefined);
		this.#statements.clear();
		this.#recent.clear();
		if (this.#active) this.wire.close();
		else this.wire.quit();
	}

	async #read(): Promise<Buffer> {
		const data = await this.wire.read();
		if (!data.length) throw mysqlError("UNEXPECTED_PACKET", "Received an empty MySQL response");
		if (data[0] === 0xff) throw serverError(data);
		return data;
	}

	async #columnDefinitions(count: number): Promise<Column[]> {
		const columns = new Array<Column>(count);
		for (let i = 0; i < count; i++) columns[i] = readColumn(await this.#read(), this.negotiated.extendedTypes);
		if (count && !this.negotiated.deprecatedEOF) legacyEOF(await this.#read());
		return columns;
	}

	#closeStatement(id: number): void {
		const packet = Buffer.allocUnsafe(4);
		packet.writeUInt32LE(id);
		this.wire.send(packet, COM_STMT_CLOSE, false);
	}

	#compatible(text: string, bindings: Buffer): Statement | undefined {
		// MySQL 8 adopts each parameter's first non-NULL type, then coerces
		// later values to it even when their execute packets declare a new type.
		const candidates = this.#statements.get(text);
		if (!candidates) return;
		for (const statement of candidates) {
			const previous = statement.bindings;
			if (bindings.length !== previous.length) continue;
			let at = 0;
			for (; at < bindings.length; at += 2) {
				if (bindings[at] !== NULL && previous[at] !== NULL &&
					(bindings[at] !== previous[at] || bindings[at + 1] !== previous[at + 1])) break;
			}
			if (at === bindings.length) return statement;
		}
	}

	#remember(statement: Statement, bindings: Buffer, cached: boolean): void {
		if (cached) {
			const previous = statement.bindings;
			for (let at = 0; at < previous.length; at += 2) {
				if (previous[at] === NULL) {
					previous[at] = bindings[at];
					previous[at + 1] = bindings[at + 1];
				}
			}
			this.#recent.delete(statement);
		} else {
			if (this.#recent.size === MAX_STATEMENTS) {
				const oldest = this.#recent.values().next().value!;
				this.#closeStatement(oldest.id);
				this.#recent.delete(oldest);
				const siblings = this.#statements.get(oldest.text)!;
				siblings.delete(oldest);
				if (!siblings.size) this.#statements.delete(oldest.text);
			}
			let siblings = this.#statements.get(statement.text);
			if (!siblings) this.#statements.set(statement.text, siblings = new Set());
			statement.bindings = bindings.length ? Buffer.from(bindings) : EMPTY;
			siblings.add(statement);
		}
		this.#recent.add(statement);
	}

	async #prepare(text: string): Promise<Statement> {
		this.wire.send(Buffer.from(text), COM_STMT_PREPARE);
		const data = await this.#read();
		if (data.length < 12 || data[0] !== 0 || !data.readUInt32LE(1)) {
			throw mysqlError("INVALID_PREPARE_OK_PACKET", "Invalid MySQL prepared statement response");
		}
		const id = data.readUInt32LE(1);
		const columnCount = data.readUInt16LE(5);
		const paramCount = data.readUInt16LE(7);
		const types = new Array<number>(paramCount);
		for (let i = 0; i < paramCount; i++) types[i] = readColumn(await this.#read(), this.negotiated.extendedTypes).type;
		if (paramCount && !this.negotiated.deprecatedEOF) legacyEOF(await this.#read());
		for (let i = 0; i < columnCount; i++) readColumn(await this.#read(), this.negotiated.extendedTypes);
		if (columnCount && !this.negotiated.deprecatedEOF) legacyEOF(await this.#read());
		this.wire.finish();
		return { id, text, paramCount, types, bindings: EMPTY };
	}

	async #results(text: string, binary: boolean, types: number[], mode: Mode): Promise<Results | Results[]> {
		let multiple: Results[] | undefined;
		for (;;) {
			const packet = await this.#read();
			let columns: Column[] | undefined;
			let outcome: Outcome;
			const result = new Results();
			if (packet[0] === 0 || packet[0] === 0xfe && packet.length < 9) {
				outcome = success(packet, !!this.options.bigint);
			} else {
				if (packet[0] === 0xfb) throw mysqlError("UNEXPECTED_PACKET", "MySQL LOCAL INFILE is not supported");
				const header = new Packet(packet);
				const count = Number(header.lenInt());
				if (!count || count > 0xffff) throw mysqlError("UNEXPECTED_PACKET", "Invalid MySQL result column count");
				header.end();
				columns = await this.#columnDefinitions(count);
				let names: (string | undefined)[] | undefined;
				if (mode === "objects") {
					const rename = this.options.transform?.column.from;
					const seen = new Set<string>();
					names = columns.map(column => {
						const name = rename ? String(rename(column.name)) : column.name;
						if (seen.has(name)) return undefined;
						seen.add(name);
						return name;
					});
				}
				for (;;) {
					const data = await this.#read();
					if (data[0] === 0xfe && data.length < MAX_FRAME) {
						outcome = this.negotiated.deprecatedEOF ? success(data, !!this.options.bigint) :
							{ status: legacyEOF(data), affected: 0, inserted: 0 };
						break;
					}
					result.push(readRow(data, columns, binary, mode, !!this.options.bigint, names));
				}
			}
			this.#status = outcome.status;
			result.count = result.length || outcome.affected;
			result.affectedRows = outcome.affected;
			result.lastInsertRowid = outcome.inserted;
			result.statement = {
				string: text, types,
				columns: columns?.map(({ name, type, table, length, flags }) => ({ name, type, table, length, flags })) ?? [],
			};
			if (outcome.status & MORE_RESULTS) (multiple ??= []).push(result);
			else {
				this.wire.finish();
				if (multiple) { multiple.push(result); return multiple; }
				return result;
			}
		}
	}

	query(text: string, values: Bindings, mode: Mode, simple: boolean, signal?: AbortSignal): Promise<Results | Results[]> {
		const { promise, resolve, reject } = Promise.withResolvers<Results | Results[]>();
		let written = false;
		const abort = () => { if (!written) reject(signal?.reason); };
		if (signal?.aborted) { abort(); return promise; }
		signal?.addEventListener("abort", abort, { once: true });
		this.#tail = this.#tail.then(async () => {
			this.#active = true;
			let reading = false;
			try {
				if (signal?.aborted) return;
				if (this.wire.failure) throw this.wire.failure;
				if (simple || !this.options.prepare && Array.isArray(values) && values.length === 0) {
					this.wire.send(Buffer.from(text), COM_QUERY);
					written = reading = true;
					resolve(await this.#results(text, false, [], mode));
					return;
				}
				if (!Array.isArray(values)) throw invalidArgType("values", "Array", values);
				const count = values.length;
				if (count > 0xffff) throw mysqlError("WRONG_NUMBER_OF_PARAMETERS_PROVIDED", "Wrong number of MySQL query parameters provided");
				const { payload, types } = executePacket(values, count);
				if (signal?.aborted) return;
				const cached = this.#compatible(text, types);
				let statement = cached;
				if (!statement) {
					reading = true;
					statement = await this.#prepare(text);
					reading = false;
					if (signal?.aborted || count !== statement.paramCount) {
						this.#closeStatement(statement.id);
						if (!signal?.aborted) throw mysqlError("WRONG_NUMBER_OF_PARAMETERS_PROVIDED", "Wrong number of MySQL query parameters provided");
						return;
					}
				}
				this.#remember(statement, types, !!cached);
				payload.writeUInt32LE(statement.id);
				this.wire.send(payload, COM_STMT_EXECUTE);
				written = reading = true;
				resolve(await this.#results(text, true, statement.types, mode));
			} catch (error) {
				if (reading) {
					if (error instanceof MySQLError && error.errno !== undefined) this.wire.finish();
					else this.wire.close(error instanceof MySQLError ? error : undefined);
				}
				reject(error);
			} finally {
				this.#active = false;
				signal?.removeEventListener("abort", abort);
			}
		});
		return promise;
	}
}

export async function openMySQL(options: ServerOptions, signal?: AbortSignal): Promise<Connection> {
	if (signal?.aborted) throw signal.reason;
	let password = options.password;
	if (typeof password === "function") {
		const supplied = password();
		if (typeof supplied === "string" || !signal) password = await supplied;
		else {
			if (signal.aborted) throw signal.reason;
			const { promise, reject } = Promise.withResolvers<never>();
			const abort = () => reject(signal.reason);
			signal.addEventListener("abort", abort, { once: true });
			try { password = await Promise.race([supplied, promise]); }
			finally { signal.removeEventListener("abort", abort); }
		}
	}
	if (signal?.aborted) throw signal.reason;
	const socket = createConnection(options.path ? { path: options.path } : { host: options.hostname, port: options.port });
	const wire = new Wire(socket);
	const abort = () => wire.close();
	signal?.addEventListener("abort", abort, { once: true });
	const timer = options.connectionTimeout ? setTimeout(() => wire.close(mysqlError("CONNECTION_TIMEOUT", "MySQL connection timed out")), options.connectionTimeout) : undefined;
	timer?.unref?.();
	try {
		const negotiated = await authenticate(wire, password, options);
		const connection = new MySQLConnection(wire, options, negotiated);
		await connection.query(SETUP, [], "objects", true);
		if (wire.failure) throw wire.failure;
		if (signal?.aborted) throw signal.reason;
		return connection;
	} catch (error) {
		wire.close();
		throw signal?.aborted ? signal.reason : error;
	} finally {
		clearTimeout(timer);
		signal?.removeEventListener("abort", abort);
	}
}
