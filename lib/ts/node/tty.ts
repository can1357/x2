// node:tty — `isatty` and the terminal streams: `ReadStream` (internal:stdin) and
// `WriteStream`, which `process.stdin` and `process.stdout`/`stderr` are on a terminal.
// Writes block until the terminal took the bytes, as Node's do. Colour depth comes from
// internal:tty, the cursor writes from node:readline; both load on first use.
//
// Ported from Node.js lib/tty.js. Copyright Joyent, Inc. and other Node contributors. MIT license.

import * as io from "internal:spawn";
import * as posix from "py:posix";
import * as sys from "py:sys";
import { OSError } from "py:builtins";
import { Writable } from "node:stream";
import { ReadStream } from "internal:stdin";
import { systemError } from "internal:bun/errors";
import * as natives from "internal:modules";
import { ObjectDefineProperty } from "internal:primordials";
import { writeBytes } from "internal:pyutil";
import { validateInt32, validateInteger } from "internal:validators";
import type * as Readline from "node:readline";

/** An environment to judge colour support by, as `process.env`. */
type Env = { [name: string]: string | undefined };

const readline = (): typeof Readline.default => natives.builtin("node:readline");

/** Whether `fd` is a descriptor number open on a terminal; false for anything else. */
export function isatty(fd: number): boolean {
	return Number.isInteger(fd) && fd >= 0 && fd <= 2147483647 && io.isatty(fd);
}

/** `[columns, rows]` of terminal `fd`, or the `errno` of the failed query. */
function windowSize(fd: number): [number, number] | number {
	try {
		const size = posix.get_terminal_size(fd);
		return [size.columns, size.lines];
	} catch (error) {
		if (error instanceof OSError) return error.errno;
		throw error;
	}
}

/**
 * `tty.WriteStream`: output to a terminal. Writes to descriptors 1 and 2 go through
 * Python's `sys.stdout`/`sys.stderr`, as `console`'s and `print`'s do, so all three stay in
 * order (and a worker's reach its parent); other descriptors are written directly, and
 * closed on destroy. `columns` and `rows` read the window size on each access until
 * assigned, as tests faking a width do; a `resize` listener subscribes the stream to
 * `SIGWINCH`.
 */
export class WriteStream extends Writable {
	readonly fd: number;
	readonly isTTY = true;
	/** The size `_refreshSize` compares against: the last it saw, or the `errno` of its query. */
	#size: [number, number] | number;

	constructor(fd: number) {
		validateInt32(fd, "fd", 0);
		super();
		this.fd = fd;
		// Node's terminal writes block, so output is never interleaved or dropped.
		io.setNonblocking(fd, false);
		this.#size = windowSize(fd);
		const refresh = () => this._refreshSize();
		this.on("newListener", (event: unknown) => {
			if (event === "resize" && this.listenerCount(event) === 0) process.on("SIGWINCH", refresh);
		});
		this.on("removeListener", (event: unknown) => {
			if (event === "resize" && this.listenerCount(event) === 0) process.removeListener("SIGWINCH", refresh);
		});
	}

	_write(chunk: Uint8Array, _encoding: string, done: (error?: Error) => void): void {
		// Static reads: the live `sys` attributes, which a computed read would look up per write.
		const stream = this.fd === 1 ? sys.stdout : this.fd === 2 ? sys.stderr : null;
		if (stream !== null) {
			try {
				writeBytes(stream, chunk);
				stream.flush();
			} catch (error) {
				if (!(error instanceof OSError)) throw error;
				return done(systemError(error.errno, "write"));
			}
			return done();
		}
		for (let offset = 0; offset < chunk.byteLength;) {
			const written = io.write(this.fd, chunk, offset);
			if (written < 0) return done(systemError(-written, "write"));
			offset += written;
		}
		done();
	}

	_destroy(error: Error | null, done: (error: Error | null) => void): void {
		if (this.fd > 2) io.close(this.fd);
		done(error);
	}

	get columns(): number | undefined {
		const size = windowSize(this.fd);
		return typeof size === "number" ? undefined : size[0];
	}

	set columns(value: number | undefined) {
		ObjectDefineProperty(this, "columns", { value, writable: true, enumerable: true, configurable: true });
	}

	get rows(): number | undefined {
		const size = windowSize(this.fd);
		return typeof size === "number" ? undefined : size[1];
	}

	set rows(value: number | undefined) {
		ObjectDefineProperty(this, "rows", { value, writable: true, enumerable: true, configurable: true });
	}

	/** Emits `resize` when the window size differs from the one the last call saw. */
	_refreshSize(): void {
		const size = windowSize(this.fd);
		if (typeof size === "number") {
			this.emit("error", systemError(size, "getWindowSize"));
			return;
		}
		const last = this.#size;
		this.#size = size;
		if (typeof last === "number" || last[0] !== size[0] || last[1] !== size[1]) this.emit("resize");
	}

	getWindowSize(): [number | undefined, number | undefined] {
		return [this.columns, this.rows];
	}

	/** Colour depth in bits (1, 4, 8 or 24) the environment `env` advertises. */
	getColorDepth(env?: Env): number {
		return natives.builtin("internal:tty").getColorDepth(env);
	}

	/** Whether the terminal shows `count` colours (16 by default); `env` may stand in for `count`. */
	hasColors(count?: number | Env, env?: Env): boolean {
		if (env === undefined && (count === undefined || (typeof count === "object" && count !== null))) {
			env = count;
			count = 16;
		} else {
			validateInteger(count, "count", 2);
		}
		return count <= 2 ** this.getColorDepth(env);
	}

	cursorTo(x: number, y?: number | (() => void), callback?: () => void): boolean {
		return readline().cursorTo(this, x, y, callback);
	}

	moveCursor(dx: number, dy: number, callback?: () => void): boolean {
		return readline().moveCursor(this, dx, dy, callback);
	}

	clearLine(dir: number, callback?: () => void): boolean {
		return readline().clearLine(this, dir, callback);
	}

	clearScreenDown(callback?: () => void): boolean {
		return readline().clearScreenDown(this, callback);
	}
}

export { ReadStream };

export default { isatty, ReadStream, WriteStream };
