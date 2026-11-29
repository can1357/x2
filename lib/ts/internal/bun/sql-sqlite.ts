import * as sqlite from "py:_sqlite3";
import * as statements from "py:_x2_sqlite3";
import * as py from "py:builtins";
import { callKw } from "internal:py";
import { pathToFileURL } from "node:url";
import { Results, SQLiteError, firstKeyword, makeRow } from "internal:bun/sql-shared";
import type { Bindings, Connection, Mode } from "internal:bun/sql-shared";
import type { SQLiteOptions } from "internal:bun/sql-options";

export function sqliteError(error: unknown, byteOffset = -1): unknown {
	if (!(error instanceof sqlite.Error)) return error;
	return new SQLiteError(py.str(error), { code: error.sqlite_errorname, errno: error.sqlite_errorcode, byteOffset });
}

function parameter(value: unknown): unknown {
	if (value == null) return null;
	switch (typeof value) {
		case "number": case "boolean": case "string": return value;
		case "bigint": return py.int(String(BigInt.asIntN(64, value)));
	}
	if (ArrayBuffer.isView(value) || value instanceof ArrayBuffer) return py.bytes(value instanceof ArrayBuffer ? new Uint8Array(value) : value);
	throw new TypeError("Binding expected string, TypedArray, boolean, number, bigint or null");
}
function bind(names: (string | null)[], values: Bindings, strict: boolean): unknown[] {
	if (Array.isArray(values)) {
		if (values.length && names.length !== values.length) throw new Error(`SQLite query expected ${names.length} values, received ${values.length}`);
		return values.length ? values.map(parameter) : Array(names.length).fill(null);
	}
	return names.map((key, index) => {
		const name = key !== null && key[0] !== "?" ? key.slice(1) : key;
		if (name !== null) {
			if (strict && name in values) return parameter(values[name]);
			if (key !== null && key in values) return parameter(values[key]);
			if (!strict && name in values) return parameter(values[name]);
		}
		if (strict) throw new Error(`Missing parameter "${name ?? `?${index + 1}`}"`);
		return null;
	});
}

export function openSQLite(options: SQLiteOptions): Connection {
	const { filename, readonly, strict, safeIntegers: safe } = options;
	const memory = filename === ":memory:";
	if (memory && readonly) throw new Error("Cannot open an anonymous database in read-only mode.");
	const uri = !memory && (readonly || options.create === false);
	const target = uri ? `${pathToFileURL(filename).href}?mode=${readonly ? "ro" : "rw"}` : filename;
	const db = callKw(sqlite.connect, [target], { timeout: 0, isolation_level: null, uri: !!uri });
	let closed = false;
	let active = 0;
	return {
		usable() { return !closed; },
		inTransaction() { return !closed && db.in_transaction; },
		close() {
			closed = true;
			if (!active) db.close();
		},
		query(text: string, values: Bindings, mode: Mode): Results {
			if (!text.length) throw new Error("SQL string mustn't be blank");
			const command = firstKeyword(text);
			const result = new Results();
			result.command = command;
			let changes = 0;
			let rowid: number | bigint | null = null;
			let first = true;
			let returnsRows = false;
			let readonlyRows = false;
			const cursor = db.cursor();
			active++;
			try {
				while (text.length) {
					let compiled;
					try { compiled = statements.prepare(db, text); }
					catch (error) { throw sqliteError(error, statements.error_offset(db)); }
					if (!compiled) {
						if (first) throw new Error("Query contained no valid SQL statement; likely empty query.");
						break;
					}
					const [statement, tail, names, readonly] = compiled;
					try {
						const rename = options.transform?.column.from;
						const columns = first ? statements.columns(statement) : undefined;
						returnsRows ||= first && py.len(columns) !== 0;
						const bound = first && !(returnsRows && !names.length) ? bind(names, values, !!strict) : Array(names.length).fill(null);
						if (first && returnsRows) {
							readonlyRows = readonly;
							const rows = statements.query(cursor, statement, bound, mode === "raw" ? 4 : mode === "values" || rename ? 2 : 1, !!safe);
							if (mode === "objects" && rename && rows.length) {
								const keys = py.list(columns).map((name: string) => String(rename(name)));
								for (const row of rows) result.push(makeRow(keys, row));
							} else for (const row of rows) result.push(row);
						} else {
							const before = db.total_changes;
							rowid = statements.query(cursor, statement, bound, 3, !!safe);
							if (!returnsRows && before !== db.total_changes) changes += statements.changes(db);
						}
					} finally { statements.finalize(statement); }
					text = tail;
					first = false;
				}
				if (returnsRows && !readonlyRows && rowid === null) {
					const [stmt] = statements.prepare(db, "SELECT last_insert_rowid()");
					try { rowid = statements.query(cursor, stmt, [], 3, !!safe); }
					finally { statements.finalize(stmt); }
				}
				result.count = returnsRows ? result.length : changes;
				result.affectedRows = readonlyRows ? 0 : result.count;
				result.lastInsertRowid = readonlyRows ? null : rowid;
				return result;
			} catch (error) { throw sqliteError(error); }
			finally { cursor.close(); if (!--active && closed) db.close(); }
		},
	};
}
