import { invalidArgValue, NodeTypeError } from "internal:errors";
import { dbError, identifier } from "internal:bun/sql-shared";
import type { Adapter, Bindings, Mode, Results, Transform } from "internal:bun/sql-shared";
import { ObjectDefineProperty, SymbolFor } from "internal:primordials";

export type QueryResult = Results | Results[];
export type Runner = (text: string, values: Bindings, mode: Mode, simple: boolean, signal: AbortSignal) => QueryResult | Promise<QueryResult>;
type Executor = ConstructorParameters<typeof Promise<QueryResult>>[0];

export class Helper {
	readonly value: unknown[];
	readonly columns: (string | number)[];
	constructor(value: unknown[], keys: (string | number)[]) {
		if (!keys.length && value[0] !== null && typeof value[0] === "object") keys = Object.keys(value[0]);
		for (const key of keys) if (typeof key !== "string" && typeof key !== "number") throw new Error(`Keys must be strings or numbers: ${String(key)}`);
		this.value = value;
		this.columns = keys;
	}
}
ObjectDefineProperty(Helper, "name", { value: "SQLHelper" });

export class PgArray {
	constructor(readonly serializedValues: string, readonly arrayType?: string) {}
	toString() { return this.serializedValues; }
	toJSON() { return this.serializedValues; }
}

export type QuerySource = { kind: "template"; parts: readonly unknown[]; values: unknown[] }
	| { kind: "unsafe" | "file"; text: unknown; values: Bindings }
	| { kind: "identifier"; text: string }
	| { kind: "invalid" };
type Task = {
	source: QuerySource; adapter: Adapter; transform?: Transform; run: Runner;
	readFile(path: unknown): Promise<string>;
	copy?: (query: Query, writable: boolean) => ReadableStream<Uint8Array> | WritableStream<string | ArrayBufferView | ArrayBuffer>;
};
export class Query extends Promise<QueryResult> {
	#task?: Task;
	#resolve?: (result: QueryResult) => void;
	#reject?: (reason: unknown) => void;
	#state: "idle" | "running" | "done" | "error" = "idle";
	#controller?: AbortController;
	#cancelled = false;
	#active = false;
	#mode: Mode = "objects";
	#simple = false;
	constructor(task: Task | Executor) {
		// The host derives capabilities from the subclass even with Promise species.
		// Use a base Promise for that capability, not another lazy SQL query.
		if (typeof task === "function") return Reflect.construct(Promise, [task]);
		let resolve: ((result: QueryResult) => void) | undefined;
		let reject: ((reason: unknown) => void) | undefined;
		super((res, rej) => { resolve = res; reject = rej; });
		this.#task = task;
		this.#resolve = resolve;
		this.#reject = reject;
		const { source } = task;
		if (source.kind === "identifier" && source.text.includes("\0")) throw invalidArgValue("name", source.text, "must not contain null bytes");
		this.#simple = (source.kind === "unsafe" || source.kind === "file") && Array.isArray(source.values) && !source.values.length;
	}
	static sourceOf(query: Query): QuerySource | undefined { return query.#task?.source; }
	static route(query: Query, run: Runner): void {
		if (query.#task) query.#task.run = run;
	}
	get active() { return this.#active; }
	set active(value: boolean) { if (!this.#cancelled && this.#state !== "error") this.#active = !!value; }
	get cancelled() { return this.#cancelled; }
	[SymbolFor("nodejs.util.inspect.custom")]() {
		return `Query { ${[this.#active && "active", this.#cancelled && "cancelled", (this.#state !== "idle" && (this.#task?.source.kind !== "identifier" && !this.#cancelled || this.#state === "done")) && "executed", this.#state === "error" && "error"].filter(Boolean).join(" ")} }`;
	}
	#tagged(): void {
		const task = this.#task;
		if (task?.source.kind === "identifier") throw dbError(task.adapter, "NOT_TAGGED_CALL", "Query not called as a tagged template literal");
	}
	#start(): void {
		const task = this.#task;
		if (!task || this.#state !== "idle") return;
		const controller = this.#controller ??= new AbortController();
		this.#state = "running";
		const reject = (error: unknown) => {
			this.#active = false;
			this.#state = "error";
			this.#reject?.(error);
		};
		const resolve = (value: QueryResult) => {
			this.#active = false;
			this.#state = "done";
			this.#resolve?.(value);
		};
		const settle = (result: QueryResult | Promise<QueryResult>) => {
			if (Array.isArray(result)) resolve(result);
			else result.then(resolve, reject);
		};
		try {
			this.#tagged();
			if (this.#cancelled) throw dbError(task.adapter, "QUERY_CANCELLED", "Query cancelled");
			this.#active = true;
			const run = (text: string, values: Bindings) => {
				if (task.adapter === "postgres" && this.#simple && Array.isArray(values) && values.length) throw new NodeTypeError("ERR_INVALID_ARG_TYPE", "simple query cannot have parameters");
				return task.run(text, values, this.#mode, this.#simple, controller.signal);
			};
			if (task.source.kind === "file") {
				const source = task.source;
				settle(task.readFile(source.text).then(text => run(text, source.values)));
			} else {
				const [text, values] = normalize(task.source, task.adapter, task.transform);
				settle(run(text, values));
			}
		} catch (error) { reject(error); }
	}
	cancel() {
		this.#cancelled = true;
		if (this.#task) this.#controller?.abort(dbError(this.#task.adapter, "QUERY_CANCELLED", "Query cancelled"));
		return this;
	}
	execute() {
		this.#start();
		Promise.prototype.then.call(this, undefined, () => {});
		return this;
	}
	async run() { this.#tagged(); return this.execute(); }
	raw() { this.#mode = "raw"; return this; }
	values() { this.#mode = "values"; return this; }
	simple() { this.#simple = true; return this; }
	#copy(writable: boolean) {
		this.#tagged();
		if (!this.#task?.copy) throw new Error("readable() and writable() are not supported by this adapter (PostgreSQL only)");
		if (this.#state !== "idle") throw Object.assign(new Error("readable() and writable() must be called before the query starts"), { code: "ERR_INVALID_STATE" });
		return this.#task.copy(this, writable);
	}
	readable() { return this.#copy(false); }
	writable() { return this.#copy(true); }
	then<T = QueryResult, U = never>(onFulfilled?: ((value: QueryResult) => T | PromiseLike<T>) | null, onRejected?: ((error: unknown) => U | PromiseLike<U>) | null): Promise<T | U> {
		this.#start();
		return Promise.prototype.then.call(this, onFulfilled, onRejected);
	}
	catch<T = never>(onRejected?: ((error: unknown) => T | PromiseLike<T>) | null): Promise<QueryResult | T> {
		this.#tagged();
		return this.then(undefined, onRejected);
	}
	finally(onFinally?: (() => void) | null): Promise<QueryResult> {
		this.#tagged();
		this.#start();
		return Promise.prototype.finally.call(this, onFinally);
	}
}
ObjectDefineProperty(Query, Symbol.species, { value: Promise });
ObjectDefineProperty(Query, Symbol.toStringTag, { value: "Query" });

function previousWord(text: string, end: number): [string, number] | undefined {
	let at = end - 1;
	while (at >= 0) {
		const char = text[at];
		if (char === "'" || char === '"' || char === "`") at = text.lastIndexOf(char, at - 1) - 1;
		else if (char === "/" && text[at - 1] === "*") at = text.lastIndexOf("/*", at - 2) - 1;
		else if (char === "\n") {
			const start = text.lastIndexOf("\n", at - 1) + 1;
			const comment = /(?:^|[^'"`])--/.exec(text.slice(start, at));
			at = comment && !/["'`]/.test(text.slice(start, start + comment.index)) ? start + comment.index - 1 : at - 1;
		} else if (/[\w$\u0080-\uffff]/.test(char)) break;
		else at--;
	}
	if (at < 0) return;
	const stop = at + 1;
	while (at > 0 && /[\w$\u0080-\uffff]/.test(text[at - 1])) at--;
	return [text.slice(at, stop).toLowerCase(), at];
}
function command(text: string): string {
	for (let end = text.length; ; ) {
		const word = previousWord(text, end);
		if (!word) return "";
		if (word[0] === "update") {
			const key = previousWord(text, word[1]);
			return key?.[0] === "key" && previousWord(text, key[1])?.[0] === "duplicate" ? "set" : "update";
		}
		if (word[0] === "insert" || word[0] === "set" || word[0] === "in" || word[0] === "where") return word[0];
		end = word[1];
	}
}
function cell(row: unknown, key: string | number): unknown {
	if (row != null) return Reflect.get(Object(row), String(key));
}

class Builder {
	text = "";
	values: unknown[] = [];
	constructor(readonly adapter: Adapter, readonly transform?: Transform) {}
	template(parts: readonly unknown[], values: unknown[]): void {
		for (let i = 0; i < parts.length; i++) {
			const part = parts[i];
			if (typeof part !== "string") throw new SyntaxError("Invalid query: SQL Fragment cannot be executed or was misused");
			this.text += part;
			if (i < values.length) this.value(values[i], " ");
		}
	}
	value(value: unknown, after: string): void {
		if (value === undefined) value = this.transform?.undefined ?? null;
		if (value instanceof Query) {
			const source = Query.sourceOf(value);
			if (source?.kind === "identifier") { this.text += identifier(this.adapter, source.text, this.transform?.column.to); return; }
			if (source?.kind === "template") { this.template(source.parts, source.values); return; }
			if (source?.kind === "file") throw new SyntaxError("sql.file() cannot be used as a fragment of another query");
			if (source?.kind === "unsafe") {
				if (typeof source.text !== "string") throw new SyntaxError("Invalid query: SQL Fragment cannot be executed or was misused");
				this.text += source.text;
				const params = source.values;
				if (Array.isArray(params)) {
					if (params.length && this.values.length && this.adapter === "postgres") throw new SyntaxError("Nested sql.unsafe() cannot have values when it follows other parameters: its $1 is the first parameter of the whole query. Use a sql`` fragment for the values");
					for (const param of params) this.values.push(param);
				} else if (this.adapter === "sqlite" && Object.keys(params).length) throw new SyntaxError("Nested sql.unsafe() cannot have named parameters: the query around it binds by position");
				return;
			}
			throw new SyntaxError("Invalid query: SQL Fragment cannot be executed or was misused");
		}
		if (value instanceof Helper) { this.helper(value); this.text += after; return; }
		if (Array.isArray(value) && value[0] instanceof Query) {
			for (const fragment of value) { this.text += " "; this.value(fragment, ""); }
			this.text += after;
			return;
		}
		if (value instanceof PgArray) {
			if (value.arrayType !== undefined) after = `::${value.arrayType}[]${after}`;
			value = value.serializedValues;
		}
		this.values.push(value);
		this.text += (this.adapter === "postgres" ? `$${this.values.length}` : "?") + after;
	}
	helper({ value: rows, columns }: Helper): void {
		const kind = command(this.text);
		if (kind === "in") {
			if (columns.length > 1) throw new SyntaxError("Cannot use WHERE IN helper with multiple columns");
			if (!rows.length) { this.text += this.adapter === "sqlite" ? "()" : "(NULL)"; return; }
			for (let i = 0; i < rows.length; i++) {
				this.text += i ? ", " : "(";
				const row = rows[i];
				if (columns.length && row === null) throw new SyntaxError("Cannot use null as an item in WHERE IN helper with a column");
				this.value(columns.length ? cell(row, columns[0]) : row, "");
			}
			this.text += ")";
			return;
		}
		if (kind === "insert") {
			if (!columns.length) throw new SyntaxError("Cannot INSERT with no columns");
			const defined = new Array<boolean>(columns.length).fill(false);
			const cells = new Array<unknown>(rows.length * columns.length);
			for (let r = 0, at = 0; r < rows.length; r++) {
				const row = rows[r];
				if (row == null) throw new SyntaxError("Cannot use null or undefined as an item in INSERT helper");
				for (let c = 0; c < columns.length; c++, at++) {
					let value = cell(row, columns[c]);
					if (value === undefined) value = this.transform?.undefined;
					cells[at] = value;
					if (value !== undefined) defined[c] = true;
				}
			}
			let separator = "(";
			for (let c = 0; c < columns.length; c++) if (defined[c]) {
				this.text += separator + identifier(this.adapter, String(columns[c]), this.transform?.column.to);
				separator = ", ";
			}
			if (separator === "(") throw new SyntaxError("Insert needs to have at least one column with a defined value");
			this.text += ") VALUES";
			for (let r = 0, at = 0; r < rows.length; r++) {
				separator = r === 0 ? "(" : ",(";
				for (let c = 0; c < columns.length; c++, at++) if (defined[c]) {
					this.text += separator;
					this.value(cells[at], "");
					separator = ", ";
				}
				this.text += ")";
			}
			return;
		}
		if (kind === "update" || kind === "set") {
			if (rows.length > 1) throw new SyntaxError("Cannot use array of objects for UPDATE");
			const row = rows[0];
			if (row == null) throw new SyntaxError("Cannot use null or undefined as an item in UPDATE helper");
			if (kind === "update") this.text += " SET ";
			let separator = "";
			for (const key of columns) {
				let value = cell(row, key);
				if (value === undefined) value = this.transform?.undefined;
				if (value === undefined) continue;
				this.text += `${separator}${identifier(this.adapter, String(key), this.transform?.column.to)} = `;
				this.value(value, "");
				separator = ", ";
			}
			if (!separator) throw new SyntaxError("Update needs to have at least one column");
			return;
		}
		throw new SyntaxError("Helpers are only allowed for INSERT, UPDATE and IN commands");
	}
}

export function normalize(source: QuerySource, adapter: Adapter, transform?: Transform): [string, Bindings] {
	if (source.kind === "unsafe") {
		if (typeof source.text !== "string") throw new SyntaxError("Invalid query: SQL Fragment cannot be executed or was misused");
		return [source.text, source.values];
	}
	if (source.kind !== "template") throw new SyntaxError("Invalid query: SQL Fragment cannot be executed or was misused");
	const builder = new Builder(adapter, transform);
	builder.template(source.parts, source.values);
	return [builder.text, builder.values];
}
