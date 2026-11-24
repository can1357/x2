// internal:stdin — process.stdin reads the inherited descriptor without owning it.
import * as io from "internal:spawn";
import * as errno from "py:errno";
import * as posix from "py:posix";
import * as termios from "py:termios";
import { Readable } from "node:stream";
import { systemError } from "internal:bun/errors";

class Stdin extends Readable {
	readonly fd = 0;
	#watch = 0;
	#referenced = true;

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
		done(error);
	}
}

class TerminalInput extends Stdin {
	readonly isTTY = true;
	isRaw = false;
	#saved: unknown;
	#restore = () => this.setRawMode(false);

	setRawMode(enabled: boolean): this {
		if (Boolean(enabled) === this.isRaw) return this;
		if (enabled) {
			const saved = termios.tcgetattr(this.fd);
			const [input, output, control, local, ispeed, ospeed, cc] = saved;
			const chars = cc.slice();
			chars[termios.VMIN] = 1;
			chars[termios.VTIME] = 0;
			// libuv's UV_TTY_MODE_RAW disables cooked input, not output processing.
			// In particular, a newline must still move the cursor to the next row's start.
			termios.tcsetattr(this.fd, termios.TCSADRAIN, [
				input & ~(termios.BRKINT | termios.ICRNL | termios.INPCK | termios.ISTRIP | termios.IXON),
				output | termios.ONLCR,
				control | termios.CS8,
				local & ~(termios.ECHO | termios.ICANON | termios.IEXTEN | termios.ISIG),
				ispeed, ospeed, chars,
			]);
			this.#saved = saved;
			process.once("exit", this.#restore);
		} else {
			termios.tcsetattr(this.fd, termios.TCSADRAIN, this.#saved);
			process.removeListener("exit", this.#restore);
		}
		this.isRaw = Boolean(enabled);
		return this;
	}
}

/** The inherited input stream; raw mode is available only on a terminal. */
export const stdin = posix.isatty(0) ? new TerminalInput() : new Stdin();
