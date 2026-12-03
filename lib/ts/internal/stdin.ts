// internal:stdin — readers of a descriptor that read only once it polls readable, so neither
// the loop nor a destroy ever waits on a read: `process.stdin`, and `tty.ReadStream`, which
// `process.stdin` is on a terminal. As libuv's handles, they close their descriptor on
// destroy unless it is one of the standard three.
import * as io from "internal:spawn";
import * as errno from "py:errno";
import * as posix from "py:posix";
import { Readable } from "node:stream";
import { systemError } from "internal:bun/errors";
import { validateInt32 } from "internal:validators";

/** `process.stdin` off a terminal, and the reading half of `tty.ReadStream`. */
export class Input extends Readable {
	readonly fd: number;
	#watch = 0;
	#referenced = true;

	constructor(fd: number, options?: object) {
		super(options);
		this.fd = fd;
	}

	_read(size: number): void {
		if (this.#watch !== 0) return;
		this.#watch = io.watch(this.fd, 1, () => {
			const bytes = io.read(this.fd, Math.max(1, size));
			if (bytes === -errno.EAGAIN || bytes === -errno.EWOULDBLOCK) return;
			this.#stop();
			if (typeof bytes === "number") this.destroy(systemError(-bytes, "read"));
			else this.push(bytes);
		});
		this.#updateRef();
	}

	#stop(): void {
		if (this.#watch === 0) return;
		io.unwatch(this.#watch);
		this.#watch = 0;
	}

	#updateRef(): void {
		if (this.#watch !== 0) io.setRef(this.#watch, this.#referenced && this.readableFlowing !== false);
	}

	pause(): this {
		super.pause();
		this.#updateRef();
		return this;
	}

	resume(): this {
		super.resume();
		this.#updateRef();
		return this;
	}

	ref(): this {
		this.#referenced = true;
		this.#updateRef();
		return this;
	}

	unref(): this {
		this.#referenced = false;
		this.#updateRef();
		return this;
	}

	_destroy(error: unknown, done: (error: unknown) => void): void {
		this.#stop();
		if (this.fd > 2) io.close(this.fd);
		done(error);
	}
}

/** `tty.ReadStream`: a terminal's input, with libuv's raw mode. */
export class ReadStream extends Input {
	readonly isTTY = true;
	isRaw = false;
	#restore = () => this.setRawMode(false);

	constructor(fd: number, options?: object) {
		validateInt32(fd, "fd", 0);
		super(fd, options);
	}

	/** Switches raw mode, which lasts until switched back or the process exits; a descriptor
	 * that is no terminal emits `error`. */
	setRawMode(enabled: boolean): this {
		const raw = Boolean(enabled);
		if (raw === this.isRaw) return this;
		const failure = io.setTtyMode(this.fd, raw);
		if (failure !== 0) {
			this.emit("error", systemError(-failure, "setRawMode"));
			return this;
		}
		if (raw) process.once("exit", this.#restore);
		else process.removeListener("exit", this.#restore);
		this.isRaw = raw;
		return this;
	}

	_destroy(error: unknown, done: (error: unknown) => void): void {
		// The descriptor closes with the stream: restore its mode now, not at exit.
		if (this.fd > 2) {
			this.setRawMode(false);
			io.forgetTty(this.fd);
		}
		super._destroy(error, done);
	}
}

/** `process.stdin`, which `process` creates once. */
export function createStdin(): Input {
	return posix.isatty(0) ? new ReadStream(0) : new Input(0);
}
