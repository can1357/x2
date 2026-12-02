import { Buffer } from "node:buffer";
import { invalidArgType, invalidArgValue } from "internal:errors";
import { file as bunFile } from "internal:bun/files";
import { parseOptions } from "internal:bun/sql-options";
import type { Options, ParsedOptions } from "internal:bun/sql-options";
import type * as SQLite from "internal:bun/sql-sqlite";
import * as natives from "internal:modules";
import type * as Postgres from "internal:bun/sql-postgres";
import type { ListenSubscription, PostgresListener } from "internal:bun/sql-postgres";
import type * as MySQL from "internal:bun/sql-mysql";
import { Helper, Query } from "internal:bun/sql-query";
import type { QuerySource, Runner } from "internal:bun/sql-query";
import { dbError, MySQLError, notifyCallback, PostgresError, Results, SQLError, SQLiteError, transactionStart, transforms } from "internal:bun/sql-shared";
import type { Bindings, Connection } from "internal:bun/sql-shared";
import { ObjectAssign, ObjectCreate, ObjectDefineProperty, ObjectSetPrototypeOf, PromiseResolve } from "internal:primordials";

type Close = { timeout?: number };
type Callback = (sql: SQLHandle) => unknown;
type OptionsArgument = Options | string | URL | null;
type QueryCall = {
	(parts: TemplateStringsArray, ...values: unknown[]): Query;
	(name: string): Query;
	(input: object, ...columns: (string | number)[]): Helper;
};
type SQLHandle = QueryCall & {
	unsafe(text: string, values?: Bindings): Query;
	file(path: string, values?: Bindings): Query;
	notify(channel: string, payload?: string): Query | Promise<never>;
	listen(channel: string, callback: (value: string) => void, ready?: () => void): Promise<ListenSubscription>;
	begin(options: string | Callback, fn?: Callback): Promise<unknown>;
	transaction: SQLHandle["begin"];
	distributed(name: string, fn: Callback): Promise<unknown>;
	beginDistributed: SQLHandle["distributed"];
	commitDistributed(name: string): Promise<unknown>;
	rollbackDistributed(name: string): Promise<unknown>;
	reserve(options?: { signal?: AbortSignal }): Promise<SQLHandle>;
	connect(): Promise<SQLHandle>;
	flush(): void;
	close(options?: Close): Promise<void>;
	end: SQLHandle["close"];
	array(values: unknown, type?: number | string): unknown;
	json(value: unknown): unknown;
	options: ParsedOptions;
	savepoint?: (name: string | Callback, fn?: string | Callback) => Promise<unknown>;
	release?: () => Promise<void>;
	[Symbol.asyncDispose](): Promise<void>;
};

type Entry = {
	connection: Connection; busy: boolean; expires: number; prepared?: boolean; work?: Promise<void>;
	timer?: ReturnType<typeof setTimeout>; death?: Error; onclose?: Set<(error: Error) => void>;
};
type Waiter = { resolve(entry: Entry): void; reject(error: unknown): void; signal?: AbortSignal; cancel(): void };
const fulfilled = PromiseResolve();
// The network adapters load on first use: PostgreSQL's pulls in `bun:ffi` and DNS, MySQL's
// `node:net`, which a program that only reads `Bun` does not need.
const postgresAdapter = (): typeof Postgres => natives.builtin("internal:bun/sql-postgres");

function entryJob<T>(entry: Entry, job: () => T | Promise<T>): Promise<T> {
	const next = (entry.work ?? fulfilled).then(job);
	entry.work = next.then(() => {}, () => {});
	return next;
}

function timeout(options?: Close): number | undefined {
	const value = options?.timeout;
	if (value == null) return;
	const seconds = Number(value);
	if (seconds > 2 ** 31 || seconds < 0 || Number.isNaN(seconds)) throw invalidArgValue("options.timeout", seconds, "must be a non-negative integer less than 2^31");
	return Math.min(seconds * 1000, 2 ** 31 - 1);
}

class Pool {
	#entries = new Set<Entry>();
	#queue: Waiter[] = [];
	#dialing = 0;
	#dialSignal = new AbortController();
	#sqlite?: Entry;
	#sqliteOpenError: unknown;
	#closing?: ReturnType<typeof Promise.withResolvers<void>>;
	#timers: ReturnType<typeof setTimeout>[] = [];
	#tornDown = false;
	#listener?: PostgresListener;
	constructor(readonly options: ParsedOptions) {
		if (options.adapter !== "sqlite") return;
		// Loaded on first use: `_sqlite3` imports `functools`, which `Bun.sql`'s other adapters
		// (and a program that only reads `Bun`) do not need.
		const { openSQLite, sqliteError }: typeof SQLite = natives.builtin("internal:bun/sql-sqlite");
		try {
			this.#sqlite = { connection: openSQLite(options), busy: false, expires: Infinity };
			this.#entries.add(this.#sqlite);
		} catch (error) {
			if (error instanceof TypeError) throw error;
			this.#sqliteOpenError = sqliteError(error);
		}
		notifyCallback(options.onconnect, this.#sqliteOpenError instanceof Error ? this.#sqliteOpenError : null);
	}
	get closed() { return this.#closing !== undefined; }
	closedError() { return dbError(this.options.adapter, "CONNECTION_CLOSED", "Connection closed"); }
	#remove(entry: Entry, err: Error | null): void {
		if (!this.#entries.delete(entry)) return;
		clearTimeout(entry.timer);
		const error = entry.death ??= err ?? this.closedError();
		entry.connection.close();
		if (entry.onclose) for (const listener of entry.onclose) listener(error);
		entry.onclose?.clear();
		if (this.options.adapter !== "sqlite") notifyCallback(this.options.onclose, err);
	}
	#teardown(): void {
		if (this.#tornDown) return;
		this.#tornDown = true;
		const error = this.closedError();
		this.#dialSignal.abort(error);
		for (const timer of this.#timers) clearTimeout(timer);
		this.#timers.length = 0;
		for (const waiter of this.#queue.splice(0)) waiter.reject(error);
		for (const entry of this.#entries) this.#remove(entry, error);
		if (this.options.adapter === "sqlite") notifyCallback(this.options.onclose, new Error("Connection closed"));
		this.#closing?.resolve();
	}
	#drained(): void {
		if (!this.#closing || this.#queue.length || this.#dialing) return;
		for (const entry of this.#entries) if (entry.busy) return;
		this.#teardown();
	}
	async close(options?: Close): Promise<void> {
		const grace = timeout(options);
		this.#closing ??= Promise.withResolvers<void>();
		this.#listener?.close();
		if (this.options.adapter === "sqlite" || grace === 0) this.#teardown();
		else {
			this.#drained();
			if (grace !== undefined && !this.#tornDown) {
				const timer = setTimeout(() => this.#teardown(), grace);
				timer.unref?.();
				this.#timers.push(timer);
			}
		}
		return this.#closing.promise;
	}
	#idle(entry: Entry): void {
		const options = this.options;
		if (options.adapter === "sqlite" || this.#queue.length || this.#closing) return;
		const lifetime = entry.expires - Date.now();
		const idle = options.idleTimeout || Infinity;
		const remaining = Math.min(idle, lifetime);
		if (!Number.isFinite(remaining)) return;
		const expiration = lifetime <= idle;
		const timer = setTimeout(() => this.#remove(entry, dbError(options.adapter, expiration ? "LIFETIME_TIMEOUT" : "IDLE_TIMEOUT", expiration ? "Connection lifetime timeout" : "Connection idle timeout")), Math.max(0, remaining));
		timer.unref?.();
		entry.timer = timer;
	}
	#pump(): void {
		if (this.#tornDown) return;
		for (const entry of this.#entries) {
			if (!this.#queue.length) break;
			if (entry.busy) continue;
			if (entry.expires <= Date.now()) { this.#remove(entry, dbError(this.options.adapter, "LIFETIME_TIMEOUT", "Connection lifetime timeout")); continue; }
			if (entry.connection.usable?.() === false) { this.#remove(entry, entry.connection.disconnected?.() ?? this.closedError()); continue; }
			entry.busy = true;
			if (entry.timer !== undefined) { clearTimeout(entry.timer); entry.timer = undefined; }
			this.#queue.shift()?.resolve(entry);
		}
		const options = this.options;
		if (options.adapter !== "sqlite") {
			while (this.#dialing < this.#queue.length && this.#entries.size + this.#dialing < options.max) {
				this.#dialing++;
				const onConnect = (connection: Connection) => {
					this.#dialing--;
					if (this.#tornDown) connection.close();
					else {
						const entry = { connection, busy: false, expires: options.maxLifetime ? Date.now() + options.maxLifetime : Infinity };
						this.#entries.add(entry);
						entry.connection.onDisconnect?.(error => this.destroy(entry, error));
						notifyCallback(options.onconnect, null);
						this.#pump();
						if (!entry.busy) this.#idle(entry);
					}
					this.#drained();
				};
				const onError = (cause: unknown) => {
					this.#dialing--;
					if (this.#tornDown) return;
					const error = cause instanceof Error ? cause : new Error(String(cause));
					notifyCallback(options.onclose, error);
					if (!this.#dialing && !this.#entries.size) for (const waiter of this.#queue.splice(0)) waiter.reject(error);
					this.#drained();
				};
				const open = options.adapter === "postgres" ? postgresAdapter().openPostgres : (natives.builtin("internal:bun/sql-mysql") as typeof MySQL).openMySQL;
				open(options, this.#dialSignal.signal).then(onConnect, onError);
			}
		}
	}
	acquire(signal?: AbortSignal): Promise<Entry> {
		if (this.closed) return Promise.reject(this.closedError());
		if (signal?.aborted) return Promise.reject(signal.reason);
		if (this.#sqliteOpenError !== undefined) return Promise.reject(this.#sqliteOpenError);
		const { promise, resolve, reject } = Promise.withResolvers<Entry>();
		const waiter: Waiter = {
			resolve(entry) { signal?.removeEventListener("abort", waiter.cancel); resolve(entry); },
			reject(error) { signal?.removeEventListener("abort", waiter.cancel); reject(error); },
			cancel: () => {
				const index = this.#queue.indexOf(waiter);
				if (index < 0) return;
				this.#queue.splice(index, 1);
				waiter.reject(signal?.reason);
				this.#pump();
				this.#drained();
			},
		};
		this.#queue.push(waiter);
		signal?.addEventListener("abort", waiter.cancel, { once: true });
		this.#pump();
		return promise;
	}
	release(entry: Entry, reserved: boolean): void {
		if (this.options.adapter !== "sqlite") {
			if (entry.connection.usable?.() === false) this.#remove(entry, entry.connection.disconnected?.() ?? this.closedError());
			else if (!entry.connection.inTransaction?.()) entry.prepared = false;
			else if ((reserved || this.options.max !== 1) && !entry.prepared) this.#remove(entry, this.closedError());
		}
		entry.busy = false;
		this.#pump();
		if (!entry.busy && this.#entries.has(entry)) this.#idle(entry);
		this.#drained();
	}
	destroy(entry: Entry, cause = this.closedError()): void { this.#remove(entry, cause); this.#pump(); this.#drained(); }
	async connect(): Promise<void> {
		if (this.closed) throw this.closedError();
		if (this.#entries.size) return;
		const entry = await this.acquire();
		this.release(entry, false);
	}
	run: Runner = (text, values, mode, simple, signal) => {
		if (this.closed) throw this.closedError();
		if (signal.aborted) throw signal.reason;
		if (this.options.adapter === "sqlite") {
			if (!this.#sqlite) throw this.#sqliteOpenError;
			return this.#sqlite.connection.query(text, values, mode, simple, signal);
		}
		if (this.options.max !== 1 && transactionStart.test(text)) throw dbError(this.options.adapter, "UNSAFE_TRANSACTION", "Only use sql.begin, sql.reserved or max: 1");
		return this.acquire(signal).then(async entry => {
			try { return await entry.connection.query(text, values, mode, simple, signal); }
			finally { this.release(entry, false); }
		});
	};
	async listen(channel: string, notify: (value: string) => void, ready?: () => void) {
		validateChannel(channel);
		if (typeof notify !== "function") throw invalidArgType("onnotify", "function", notify);
		if (ready !== undefined && typeof ready !== "function") throw invalidArgType("onlisten", "function", ready);
		if (this.options.adapter !== "postgres") throw new Error("LISTEN/NOTIFY is not supported by this adapter (PostgreSQL only)");
		if (this.closed) throw this.closedError();
		return (this.#listener ??= new (postgresAdapter().PostgresListener)(this.options)).listen(channel, notify, ready);
	}
}

class Scope {
	accepting = true;
	failure?: Error;
	#work = fulfilled;
	#children = fulfilled;
	#end?: Promise<unknown>;
	#interrupt?: (error: Error) => void;
	#copies?: Set<Query>;
	#counter = 0;
	commands?: Commands;
	constructor(readonly pool: Pool, readonly entry: Entry, readonly kind: "reservation" | "transaction" | "savepoint", readonly parent?: Scope, readonly distributed = false) {}
	get root(): Scope { return this.kind === "savepoint" && this.parent ? this.parent.root : this; }
	refusal(): Error {
		return this.failure ?? this.root.failure ?? this.parent?.failure ?? this.entry.death ?? (this.kind === "reservation" || this.pool.closed ? this.pool.closedError() : dbError(this.pool.options.adapter, "INVALID_TRANSACTION_STATE", "cannot run a query after its transaction or savepoint ended"));
	}
	chain<T>(job: () => Promise<T> | T): Promise<T> {
		const next = entryJob(this.entry, () => {
			if (this.entry.death) throw this.entry.death;
			return job();
		});
		this.#work = next.then(() => {}, error => {
			if (!this.entry.death && this.entry.connection.usable?.() === false) {
				this.pool.destroy(this.entry, this.entry.connection.disconnected?.() ?? (error instanceof Error ? error : this.pool.closedError()));
			}
		});
		return next;
	}
	child<T>(job: () => Promise<T>): Promise<T> {
		const next = this.#children.then(job);
		this.#children = next.then(() => {}, () => {});
		return next;
	}
	run: Runner = (text, values, mode, simple, signal) => {
		if (!this.accepting || !this.root.accepting || this.parent?.accepting === false || this.entry.death || this.kind !== "reservation" && this.pool.options.adapter === "sqlite" && this.entry.connection.inTransaction?.() === false) throw this.refusal();
		return this.chain(() => {
			if (signal.aborted) throw signal.reason;
			if (this.kind !== "reservation" && this.pool.options.adapter === "sqlite" && this.entry.connection.inTransaction?.() === false) throw this.refusal();
			return this.entry.connection.query(text, values, mode, simple, signal);
		});
	};
	internal(text: string) { return this.chain(() => this.entry.connection.query(text, [], "objects", true)); }
	async call(callback: Callback): Promise<unknown> {
		if (this.entry.death) throw this.entry.death;
		const listeners = this.entry.onclose ??= new Set();
		const closed = Promise.withResolvers<never>();
		const interrupt = (error: Error) => { this.accepting = false; this.failure = error; closed.reject(error); };
		listeners.add(interrupt);
		this.#interrupt = interrupt;
		const user = async () => {
			const result = await callback(makeHandle(this.pool, this));
			return Array.isArray(result) && !Results.isResult(result) ? Promise.all(result) : result;
		};
		try { return await Promise.race([closed.promise, user()]); }
		finally {
			listeners.delete(interrupt);
			this.#interrupt = undefined;
		}
	}
	trackCopy(query: Query): void {
		const scopes: Scope[] = [];
		for (let scope: Scope | undefined = this; scope; scope = scope.parent) {
			(scope.#copies ??= new Set()).add(query);
			scopes.push(scope);
		}
		const forget = () => {
			for (const scope of scopes) scope.#copies?.delete(query);
		};
		query.then(forget, forget);
	}
	#cancelCopies(): Promise<PromiseSettledResult<unknown>[]> | undefined {
		const copies = this.#copies;
		if (!copies?.size) return;
		for (const query of copies) query.cancel();
		return Promise.allSettled(copies);
	}
	async settle(commit: boolean, commands: Commands, forced = false): Promise<unknown> {
		return this.#end ??= this.#settle(commit, commands, forced);
	}
	async #settle(commit: boolean, commands: Commands, forced: boolean): Promise<unknown> {
		if (!forced) await this.#children;
		this.accepting = false;
		const copies = this.#cancelCopies();
		let copyError: PromiseRejectedResult | undefined;
		if (copies) {
			const cancelled = await copies;
			copyError = cancelled.find(item => item.status === "rejected");
		}
		await this.#work;
		if (this.pool.options.adapter === "sqlite") {
			const db = this.entry.connection;
			return this.chain(() => {
				if (db.inTransaction?.() === false) {
					if (commit) throw this.refusal();
					return;
				}
				try { return db.query(commit ? commands.commit : commands.rollback, [], "objects", true); }
				catch (error) {
					// A failed COMMIT can leave SQLite's transaction open; perform
					// the rollback before another microtask can write into it.
					if (commit && db.inTransaction?.()) {
						try { db.query(commands.rollback, [], "objects", true); } catch {}
					}
					throw error;
				}
			});
		}
		if (commands.beforeEnd) await this.internal(commands.beforeEnd);
		try {
			const answer = await this.internal(commit && !copyError ? commands.commit : commands.rollback);
			if (commit && copyError) throw copyError.reason;
			return answer;
		}
		catch (error) {
			if (commit && !copyError && this.kind === "savepoint") await this.internal(commands.rollback).catch(() => {});
			throw error;
		}
	}
	get finishing() { return this.#end; }
	savepoint(name: string): string { return `s${this.root.#counter++}${name ? `_${name}` : ""}`; }
	async release(): Promise<void> {
		if (!this.accepting) return;
		this.accepting = false;
		const idle = async () => {
			await this.#cancelCopies();
			await this.#children;
			await this.#work;
			this.pool.release(this.entry, true);
		};
		void idle();
	}
	async close(options?: Close): Promise<void> {
		const grace = timeout(options) ?? 0;
		if (!this.accepting) return;
		this.accepting = false;
		this.failure = this.pool.closedError();
		if (this.kind === "reservation") {
			if (grace) {
				const wait = Promise.withResolvers<void>();
				const timer = setTimeout(wait.resolve, grace);
				try { await Promise.race([Promise.all([this.#work, this.#children]), wait.promise]); }
				finally { clearTimeout(timer); }
			}
			this.pool.destroy(this.entry);
		} else {
			const root = this.root;
			root.accepting = false;
			root.failure = this.failure;
			try { await root.settle(false, root.commands ?? { begin: "BEGIN", commit: "COMMIT", rollback: "ROLLBACK" }, true); }
			finally { root.#interrupt?.(this.failure); if (this !== root) this.#interrupt?.(this.failure); }
		}
	}
}

type Commands = { begin: string; commit: string; rollback: string; beforeEnd?: string };
function validateName(name: string): void {
	if (typeof name !== "string") throw new Error("Distributed transaction name must be a string.");
	if (name.includes("'") || name.includes("\0")) throw new Error("Distributed transaction name cannot contain single quotes.");
}
function commandsFor(pool: Pool, options: string | undefined, distributed: boolean): Commands {
	const adapter = pool.options.adapter;
	const mysql = adapter === "mysql" || adapter === "mariadb";
	if (distributed) {
		if (options === undefined) throw invalidArgValue("name", options, "must be a string");
		if (adapter === "sqlite") throw new Error("This adapter doesn't support distributed transactions.");
		validateName(options);
		const name = `'${options}'`;
		return mysql ? { begin: `XA START ${name}`, beforeEnd: `XA END ${name}`, commit: `XA PREPARE ${name}`, rollback: `XA ROLLBACK ${name}` }
			: { begin: "BEGIN", commit: `PREPARE TRANSACTION ${name}`, rollback: "ROLLBACK" };
	}
	const up = options?.toUpperCase();
	if (adapter === "sqlite" && (up === "READONLY" || up === "READ")) throw new Error(`SQLite doesn't support '${options}' transaction mode. Use DEFERRED, IMMEDIATE, or EXCLUSIVE.`);
	if (options && !/^[A-Za-z ,]*$/.test(options)) throw new Error("Transaction options can only contain letters, spaces, and commas.");
	const begin = mysql ? "START TRANSACTION" : "BEGIN";
	return { begin: options ? `${begin} ${options}` : begin, commit: "COMMIT", rollback: "ROLLBACK" };
}
async function runTransaction(scope: Scope, callback: Callback, commands: Commands): Promise<unknown> {
	scope.commands = commands;
	if (commands.begin) await scope.internal(commands.begin);
	let value: unknown;
	let failure: { error: unknown } | undefined;
	try { value = await scope.call(callback); }
	catch (error) { failure = { error }; }
	const finishing = scope.finishing ?? scope.root.finishing;
	if (finishing || scope.failure || scope.root.failure || scope.parent?.failure || scope.entry.death) {
		if (finishing) await finishing.catch(() => {});
		if (failure) throw failure.error;
		throw scope.refusal();
	}
	let end: unknown;
	try { end = await scope.settle(!failure, commands); }
	catch (error) {
		if (failure && error instanceof Error) Object.defineProperty(error, "cause", { value: failure.error, writable: true, configurable: true });
		throw error;
	}
	if (failure) throw failure.error;
	if (scope.kind === "transaction" && end instanceof Results && end.command === "ROLLBACK") throw dbError("postgres", "COMMIT_ROLLED_BACK", "COMMIT was rolled back by the server because the transaction was already aborted");
	if (scope.distributed) scope.entry.prepared = true;
	return value;
}
function begin(pool: Pool, scope: Scope | undefined, distributed: boolean, optionsOrFn: string | Callback, fn?: Callback): Promise<unknown> {
	if (scope && scope.kind !== "reservation") throw dbError(pool.options.adapter, "INVALID_TRANSACTION_STATE", scope.root.distributed
		? `cannot call ${distributed ? "beginDistributed" : "begin"} inside a distributed transaction`
		: "cannot call begin inside a transaction use savepoint() instead");
	return startTransaction(pool, scope, distributed, optionsOrFn, fn);
}
async function startTransaction(pool: Pool, reservation: Scope | undefined, distributed: boolean, optionsOrFn: string | Callback, fn?: Callback): Promise<unknown> {
	if (reservation ? !reservation.accepting : pool.closed) throw pool.closedError();
	const callback = !distributed && typeof optionsOrFn === "function" ? optionsOrFn : fn;
	const options = typeof optionsOrFn === "string" ? optionsOrFn : undefined;
	if (options === undefined && (distributed || typeof optionsOrFn !== "function")) throw invalidArgValue(distributed ? "name" : "options", optionsOrFn, "must be a string");
	if (typeof callback !== "function") throw invalidArgValue("fn", callback, "must be a function");
	const commands = commandsFor(pool, options, distributed);
	if (reservation) return reservation.child(() => runTransaction(new Scope(pool, reservation.entry, "transaction", reservation, distributed), callback, commands));
	const entry = await pool.acquire();
	try { return await runTransaction(new Scope(pool, entry, "transaction", undefined, distributed), callback, commands); }
	finally { pool.release(entry, true); }
}
async function savepoint(scope: Scope, nameOrFn: string | Callback, fnOrName?: string | Callback): Promise<unknown> {
	if (scope.root.distributed) throw dbError(scope.pool.options.adapter, "INVALID_TRANSACTION_STATE", "cannot call savepoint inside a distributed transaction");
	if (!scope.accepting || !scope.root.accepting || scope.entry.death) throw scope.refusal();
	const callback = typeof fnOrName === "function" ? fnOrName : nameOrFn;
	if (typeof callback !== "function") throw invalidArgValue("fn", callback, "must be a function");
	const raw = typeof fnOrName === "function" ? (typeof nameOrFn === "function" ? "" : nameOrFn) : fnOrName;
	const name = scope.savepoint(raw ? String(raw).replace(/[^a-zA-Z0-9_]/g, "_") : "");
	const commands = { begin: `SAVEPOINT ${name}`, commit: `RELEASE SAVEPOINT ${name}`, rollback: `ROLLBACK TO SAVEPOINT ${name}` };
	return scope.child(async () => {
		await scope.internal(commands.begin);
		return runTransaction(new Scope(scope.pool, scope.entry, "savepoint", scope), callback, { ...commands, begin: "" });
	});
}

function validateChannel(channel: string): void {
	if (typeof channel !== "string" || !channel.length) throw invalidArgValue("channel", channel, "must be a non-empty string");
	if (channel.includes("\0")) throw invalidArgValue("channel", channel, "must not contain null bytes");
	if (Buffer.byteLength(channel) > 63) throw invalidArgValue("channel", channel, "must be at most 63 bytes");
}
async function reserve(pool: Pool, options?: { signal?: AbortSignal }): Promise<SQLHandle> {
	if (pool.closed) throw pool.closedError();
	if (pool.options.adapter === "sqlite") throw new Error("This adapter doesn't support connection reservation");
	const signal = options?.signal;
	if (signal !== undefined && !(signal instanceof AbortSignal)) throw invalidArgType("options.signal", "AbortSignal", signal);
	const entry = await pool.acquire(signal);
	const scope = new Scope(pool, entry, "reservation");
	const handle = makeHandle(pool, scope);
	reservations.register(handle, scope, scope);
	return handle;
}
const reservations = new FinalizationRegistry<Scope>(scope => { void scope.release(); });

function makeHandle(pool: Pool, scope?: Scope): SQLHandle {
	const { options } = pool;
	const runner = scope?.run ?? pool.run;
	function query(source: QuerySource): Query {
		return new Query({
			source, adapter: options.adapter, transform: options.transform, run: runner,
			readFile: path => bunFile(path).text(),
			copy: options.adapter === "postgres" ? (q, writable) => {
				const stream = postgresAdapter().postgresCopy(q, writable, async job => {
					if (scope) {
						if (!scope.accepting) throw scope.refusal();
						return scope.chain(() => job(scope.entry.connection));
					}
					const entry = await pool.acquire();
					try { return await job(entry.connection); }
					finally { pool.release(entry, false); }
				});
				if (scope) scope.trackCopy(q);
				return stream;
			} : undefined,
		});
	}
	function unsafe(text: string, values?: Bindings): Query {
		return query({ kind: "unsafe", text, values: Array.isArray(values) ? values.slice() : values && typeof values === "object" ? values : [] });
	}
	function file(path: string, values?: Bindings): Query {
		return query({ kind: "file", text: path, values: Array.isArray(values) ? values.slice() : values && typeof values === "object" ? values : [] });
	}
	function tag(parts: TemplateStringsArray, ...values: unknown[]): Query;
	function tag(name: string): Query;
	function tag(input: object, ...columns: (string | number)[]): Helper;
	function tag(first: unknown, ...values: unknown[]): Query | Helper {
		if (typeof first === "string") return query({ kind: "identifier", text: first });
		if (Array.isArray(first) && Object.hasOwn(first, "raw") && Array.isArray(Reflect.get(first, "raw"))) {
			if (Object.prototype.propertyIsEnumerable.call(first, "raw")) throw invalidArgValue("strings", first, "has an enumerable 'raw' property, so it is not a template object. Use sql.unsafe(), or define 'raw' with Object.defineProperty()");
			return query({ kind: "template", parts: first, values });
		}
		if (first === null || (typeof first === "object" && !(first instanceof Query) && !(first instanceof Helper))) {
			const keys: (number | string)[] = [];
			for (const key of values) {
				if (typeof key !== "string" && typeof key !== "number") throw new Error(`Keys must be strings or numbers: ${String(key)}`);
				keys.push(key);
			}
			return new Helper(Array.isArray(first) ? first : [first], keys);
		}
		return query({ kind: "invalid" });
	}
	async function finishDistributed(commit: boolean, name: string) {
		if (options.adapter === "sqlite") throw new Error("SQLite doesn't support distributed transactions.");
		validateName(name);
		const operation = commit ? "COMMIT" : "ROLLBACK";
		return await unsafe(options.adapter === "postgres" ? `${operation} PREPARED '${name}'` : `XA ${operation} '${name}'`).execute();
	}
	const close = (closeOptions?: Close) => scope ? scope.close(closeOptions) : pool.close(closeOptions);
	const tx = (options: string | Callback, fn?: Callback) => begin(pool, scope, false, options, fn);
	const txDistributed = (name: string, fn: Callback) => begin(pool, scope, true, name, fn);
	const handle = Object.assign(tag, {
		unsafe, file,
		notify(channel: string, payload?: string) {
			validateChannel(channel);
			if (payload === undefined) payload = "";
			else if (typeof payload !== "string") throw invalidArgType("payload", "string", payload);
			if (options.adapter !== "postgres") return Promise.reject(new Error("LISTEN/NOTIFY is not supported by this adapter (PostgreSQL only)"));
			return unsafe("SELECT pg_notify($1, $2)", [channel, payload]).execute();
		},
		commitDistributed: finishDistributed.bind(undefined, true), rollbackDistributed: finishDistributed.bind(undefined, false),
		reserve: reserve.bind(undefined, pool), listen: pool.listen.bind(pool),
		array(values: unknown, type?: number | string) {
			if (options.adapter === "sqlite") throw new Error("SQLite doesn't support arrays");
			if (options.adapter !== "postgres") throw new Error("MySQL doesn't support arrays");
			return postgresAdapter().postgresArray(values, type);
		},
		json(value: unknown) { return options.adapter === "postgres" ? new (postgresAdapter().PostgresJSON)(value) : JSON.stringify(value); },
		options,
		async connect(): Promise<SQLHandle> {
			if (scope) { if (!scope.accepting) throw scope.refusal(); }
			else await pool.connect();
			return handle;
		},
		flush() { if (scope && !scope.accepting) throw scope.refusal(); },
		transaction: tx, begin: tx, distributed: txDistributed, beginDistributed: txDistributed,
	});
	const end = { end: close, close, [Symbol.asyncDispose]: () => close() };
	Object.defineProperty(handle, "name", { value: "sql", configurable: true });
	if (scope && scope.kind !== "reservation") return Object.setPrototypeOf(Object.assign(handle, { savepoint: savepoint.bind(undefined, scope) }, end), SQL.prototype);
	if (scope) {
		const release = () => { reservations.unregister(scope); return scope.release(); };
		return Object.setPrototypeOf(Object.assign(handle, end, { release, [Symbol.dispose]: release, [Symbol.asyncDispose]: release }), SQL.prototype);
	}
	return Object.setPrototypeOf(Object.assign(handle, end), SQL.prototype);
}

export function SQL(first: OptionsArgument | undefined = undefined, options: Options = {}): SQLHandle {
	if (new.target !== undefined && new.target.prototype !== SQL.prototype) throw new TypeError("Bun.SQL cannot be subclassed. Its methods are own properties of the client, so a subclass cannot override them. Wrap the client instead.");
	return makeHandle(new Pool(parseOptions(first, options)));
}
ObjectDefineProperty(SQL, "prototype", { value: ObjectCreate(Function.prototype, { constructor: { value: SQL, writable: true, configurable: true } }), writable: false });
ObjectAssign(SQL, { SQLError, PostgresError, SQLiteError, MySQLError }, transforms);

let defaultClient: SQLHandle | undefined;
function defaultSQL(): SQLHandle { return defaultClient ??= SQL(); }
export function sql(first: OptionsArgument | TemplateStringsArray | undefined, second?: Options): SQLHandle | Query | Helper {
	if (new.target) return SQL(Array.isArray(first) ? Object.assign({}, first) : first, second);
	return Reflect.apply(defaultSQL(), undefined, arguments);
}
const methods = ["unsafe", "file", "notify", "commitDistributed", "rollbackDistributed", "reserve", "listen", "array", "json", "connect", "flush", "begin", "transaction", "beginDistributed", "distributed", "close", "end"] as const;
for (let i = 0; i < methods.length; i++) {
	const name = methods[i];
	ObjectDefineProperty(sql, name, { value: (...args: unknown[]) => Reflect.apply(defaultSQL()[name], undefined, args), enumerable: true, configurable: true, writable: true });
}
ObjectDefineProperty(sql, "options", { get: function defaultSQLOptions() { return defaultSQL().options; } });
ObjectDefineProperty(sql, Symbol.asyncDispose, { get: function defaultSQLAsyncDispose() { return defaultSQL()[Symbol.asyncDispose]; } });
ObjectSetPrototypeOf(sql, SQL.prototype);

export const postgres = sql;
export default { SQL, sql, postgres };
