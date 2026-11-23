// internal:bun/terminal — `Bun.Terminal`: a pseudo-terminal whose slave a child process can use
// as its controlling terminal (src/runtime/api/bun/Terminal.rs at bun-v1.4.4).
//
// The master is read and written through the host reactor (ADR 0185) under one watch: every chunk goes to the `data`
// callback as a Buffer; end of file (or the master's EIO once every slave is closed) ends the
// reader and calls `exit(terminal, 0, null)` (1 after a read error). Writes are buffered
// like a FileSink's and `drain(terminal)` runs once a backlog drained. The reader keeps the
// event loop alive until it ends, the terminal closes or `unref()`. A terminal created by
// `Bun.spawn({ terminal: {...} })` releases the parent's slave once the child exited, so the
// reader sees end of file after the child's last output.

import * as io from "internal:spawn";
import * as errno from "py:errno";
import { Buffer } from "node:buffer";
import { systemError } from "internal:bun/errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (...args: Dynamic[]) => unknown;

const READABLE = 1;
const WRITABLE = 2;
const HANGUP = 4;
const ERROR = 8;
const EAGAIN: number = errno.EAGAIN;
const MAX_TERM_NAME_LEN = 128;

/** Options of a terminal, parsed as `Options::parse_from_js`. */
export interface TerminalOptions {
	cols: number;
	rows: number;
	data: Callback | null;
	exit: Callback | null;
	drain: Callback | null;
}

/** A coerced int32 option (`undefined`/`null`: absent). */
function optionalInt(options: Dynamic, name: string): number | undefined {
	const value = options[name];
	if (value === undefined || value === null) return undefined;
	return Number(value) | 0;
}

function optionalCallback(options: Dynamic, name: string): Callback | null {
	const value = options[name];
	return typeof value === "function" ? value : null;
}

export function parseOptions(options: Dynamic): TerminalOptions {
	const parsed: TerminalOptions = { cols: 80, rows: 24, data: null, exit: null, drain: null };
	const cols = optionalInt(options, "cols");
	if (cols !== undefined && cols > 0 && cols <= 65535) parsed.cols = cols;
	const rows = optionalInt(options, "rows");
	if (rows !== undefined && rows > 0 && rows <= 65535) parsed.rows = rows;
	const name = options.name;
	if (name !== undefined && name !== null && Buffer.byteLength(String(name)) > MAX_TERM_NAME_LEN) {
		throw new Error(`Terminal name too long (max ${MAX_TERM_NAME_LEN} characters)`);
	}
	parsed.data = optionalCallback(options, "data");
	parsed.exit = optionalCallback(options, "exit");
	parsed.drain = optionalCallback(options, "drain");
	return parsed;
}

const kCreate = Symbol("Terminal.create");
/** Package-private hooks `Bun.spawn` uses. */
export const kSlaveFd = Symbol("Terminal.slaveFd");
export const kInlineSpawned = Symbol("Terminal.inlineSpawned");
export const kMarkInlineSpawned = Symbol("Terminal.markInlineSpawned");
export const kChildExited = Symbol("Terminal.childExited");

export class Terminal {
	#master: number;
	#slave: number;
	#options: TerminalOptions;
	#token = 0;
	#events = 0;
	#chunks: Uint8Array[] = [];
	#offset = 0;
	#closed = false;
	#readerDone = false;
	#writerDone = false;
	#inlineSpawned = false;
	#refed = true;

	constructor(options?: unknown, token?: symbol) {
		if (options === null || (typeof options !== "object" && typeof options !== "function")) {
			throw new Error("Terminal constructor requires an options object");
		}
		const parsed = token === kCreate ? (options as TerminalOptions) : parseOptions(options);
		const opened = io.openpty(parsed.cols, parsed.rows);
		if (typeof opened === "number") throw new Error("Failed to open PTY");
		this.#master = opened[0];
		this.#slave = opened[1];
		this.#options = parsed;
		io.setNonblocking(this.#master, true);
		this.#setEvents(READABLE);
	}

	/** A terminal for `Bun.spawn({ terminal: options })`. */
	static fromSpawnOptions(options: Dynamic): Terminal {
		return new Terminal(parseOptions(options), kCreate);
	}

	get closed(): boolean {
		return this.#closed;
	}

	get inputFlags(): number {
		return this.#flag(0);
	}
	set inputFlags(value: number) {
		this.#setFlag(0, value);
	}

	get outputFlags(): number {
		return this.#flag(1);
	}
	set outputFlags(value: number) {
		this.#setFlag(1, value);
	}

	get localFlags(): number {
		return this.#flag(3);
	}
	set localFlags(value: number) {
		this.#setFlag(3, value);
	}

	get controlFlags(): number {
		return this.#flag(2);
	}
	set controlFlags(value: number) {
		this.#setFlag(2, value);
	}

	write(data?: unknown): number {
		if (this.#closed) throw new Error("Terminal is closed");
		if (data === undefined || data === null) throw new Error("write() requires data argument");
		let bytes: Uint8Array;
		if (typeof data === "string") bytes = Buffer.from(data, "utf8");
		else if (ArrayBuffer.isView(data)) bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice();
		else if (data instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && data instanceof SharedArrayBuffer)) {
			bytes = new Uint8Array(data as ArrayBuffer).slice();
		} else throw new Error("write() argument must be a string or ArrayBuffer");
		const length = bytes.length;
		if (length === 0) return 0;
		if (this.#writerDone) return length;
		const hadBacklog = this.#chunks.length > 0;
		this.#chunks.push(bytes);
		if (!hadBacklog) this.#flush(false);
		return length;
	}

	resize(cols?: unknown, rows?: unknown): void {
		if (this.#closed) throw new Error("Terminal is closed");
		const c = typeof cols === "number" ? cols | 0 : 0;
		if (!(c > 0 && c <= 65535)) throw new Error("resize() requires valid cols argument");
		const r = typeof rows === "number" ? rows | 0 : 0;
		if (!(r > 0 && r <= 65535)) throw new Error("resize() requires valid rows argument");
		if (io.resize(this.#master, c, r) !== 0) throw new Error("Failed to resize terminal");
		this.#options.cols = c;
		this.#options.rows = r;
	}

	setRawMode(enabled?: unknown): void {
		if (this.#closed) throw new Error("Terminal is closed");
		if (io.setTtyMode(this.#master, Boolean(enabled)) !== 0) throw new Error("Failed to set raw mode");
	}

	ref(): void {
		this.#refed = true;
		if (this.#token !== 0) io.setRef(this.#token, true);
	}

	unref(): void {
		this.#refed = false;
		if (this.#token !== 0) io.setRef(this.#token, false);
	}

	close(): void {
		this.#close();
	}

	[Symbol.asyncDispose](): Promise<void> {
		this.#close();
		return Promise.resolve();
	}

	get [Symbol.toStringTag](): string {
		return "Terminal";
	}

	/** The slave the child uses as its stdio (-1 once released). */
	get [kSlaveFd](): number {
		return this.#slave;
	}

	get [kInlineSpawned](): boolean {
		return this.#inlineSpawned;
	}

	[kMarkInlineSpawned](): void {
		this.#inlineSpawned = true;
	}

	/** The inline child exited: drain what it wrote, then release the parent's slave. */
	[kChildExited](): void {
		if (this.#closed) return;
		this.#onReadable();
		if (this.#slave >= 0) {
			io.close(this.#slave);
			this.#slave = -1;
		}
		this.#onReadable();
	}

	#flag(which: number): number {
		if (this.#closed) return 0;
		const flags = io.termios(this.#master);
		return typeof flags === "number" ? 0 : flags[which];
	}

	#setFlag(which: number, value: unknown): void {
		if (this.#closed) return;
		io.setTermios(this.#master, which, Number(value) >>> 0);
	}

	/**
	 * Sets the master's watch to `events`: `READABLE` while the reader runs, `WRITABLE` while
	 * a write backlog waits; the watch goes away with the last of them.
	 */
	#setEvents(events: number): void {
		if (events === this.#events) return;
		this.#events = events;
		if (events === 0) {
			io.unwatch(this.#token);
			this.#token = 0;
		} else if (this.#token === 0) {
			this.#token = io.watch(this.#master, events, (bits: number) => this.#onReady(bits));
			if (!this.#refed) io.setRef(this.#token, false);
		} else io.setEvents(this.#token, events);
	}

	#onReady(bits: number): void {
		if (bits & (READABLE | HANGUP | ERROR)) this.#onReadable();
		if (this.#chunks.length > 0 && bits & (WRITABLE | HANGUP | ERROR)) this.#flush(true);
	}

	#onReadable(): void {
		while (!this.#readerDone && !this.#closed) {
			const chunk = io.read(this.#master, 65536);
			if (typeof chunk === "number") {
				if (-chunk === EAGAIN) return;
				this.#finishReader(1);
				return;
			}
			if (chunk === null) {
				this.#finishReader(0);
				return;
			}
			const callback = this.#options.data;
			if (callback !== null) callback(this, Buffer.from(chunk.buffer, chunk.byteOffset, chunk.length));
		}
	}

	#finishReader(code: number): void {
		if (this.#readerDone) return;
		this.#readerDone = true;
		this.#endWriter();
		const exit = this.#options.exit;
		if (exit !== null) exit(this, code, null);
	}

	/** Writes the backlog until done or the master is full; `drain` runs once a backlog drained. */
	#flush(fromBacklog: boolean): void {
		while (this.#chunks.length > 0 && !this.#writerDone) {
			const chunk = this.#chunks[0];
			const written: number = io.write(this.#master, chunk, this.#offset);
			if (written < 0) {
				if (-written === EAGAIN) {
					this.#setEvents(READABLE | WRITABLE);
					return;
				}
				this.#chunks = [];
				this.#close();
				throw systemError(-written, "write");
			}
			this.#offset += written;
			if (this.#offset >= chunk.length) {
				this.#chunks.shift();
				this.#offset = 0;
			}
		}
		this.#setEvents(READABLE);
		const drain = this.#options.drain;
		if (fromBacklog && drain !== null) drain(this);
	}

	#endWriter(): void {
		this.#writerDone = true;
		this.#chunks = [];
		this.#setEvents(0);
	}

	#close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#endWriter();
		this.#readerDone = true;
		io.forgetTty(this.#master);
		io.close(this.#master);
		if (this.#slave >= 0) io.close(this.#slave);
		this.#slave = -1;
	}
}

export default { Terminal, parseOptions };
