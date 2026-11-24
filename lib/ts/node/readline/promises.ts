// node:readline/promises — promise-based questions and batched terminal writes.
import { LineReader, type LineInput, type LineOptions, type LineOutput } from "internal:readline";
import { invalidArgType } from "internal:errors";

/** Asks one question at a time over a borrowed input/output pair. */
export class Interface extends LineReader {
	async question(query: string, options?: { signal?: AbortSignal }): Promise<string> {
		const { promise, resolve, reject } = Promise.withResolvers<string>();
		this.ask(query, options?.signal, resolve, reject);
		return promise;
	}
}

/** Open a line-oriented input interface. Closing it leaves the underlying streams open. */
export function createInterface(input: LineOptions | LineInput, output?: LineOutput, completer?: unknown, terminal?: boolean): Interface {
	return new Interface(input, output, completer, terminal);
}

/** Queues cursor/erase operations until `commit`, or writes immediately with `autoCommit`. */
export class Readline {
	#stream: LineOutput;
	#ops = "";
	#auto: boolean;
	constructor(stream: LineOutput, options?: { autoCommit?: boolean }) {
		if (!stream || typeof stream.write !== "function") throw invalidArgType("stream", "Writable", stream);
		this.#stream = stream;
		this.#auto = Boolean(options?.autoCommit);
	}
	#queue(sequence: string): this {
		if (this.#auto) process.nextTick(() => this.#stream.write(sequence));
		else this.#ops += sequence;
		return this;
	}
	cursorTo(x: number, y?: number): this { return this.#queue(y === undefined ? `\x1b[${x + 1}G` : `\x1b[${y + 1};${x + 1}H`); }
	moveCursor(dx: number, dy: number): this {
		if (dx) this.#queue(`\x1b[${Math.abs(dx)}${dx < 0 ? "D" : "C"}`);
		if (dy) this.#queue(`\x1b[${Math.abs(dy)}${dy < 0 ? "A" : "B"}`);
		return this;
	}
	clearLine(dir: number): this { return this.#queue(`\x1b[${dir < 0 ? 1 : dir > 0 ? 0 : 2}K`); }
	clearScreenDown(): this { return this.#queue("\x1b[0J"); }
	commit(): Promise<void> {
		const { promise, resolve } = Promise.withResolvers<void>();
		this.#stream.write(this.#ops, resolve);
		this.#ops = "";
		return promise;
	}
	rollback(): this { this.#ops = ""; return this; }
}

export default { Interface, Readline, createInterface };
