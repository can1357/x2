// Shared input state for node:readline and its promise interface. A question takes
// the next line instead of emitting it; closing always releases the borrowed input.
import { EventEmitter } from "node:events";
import { StringDecoder } from "node:string_decoder";
import { codedError, invalidArgType } from "internal:errors";

export interface LineInput extends EventEmitter {
	resume(): unknown;
	pause(): unknown;
	setRawMode?(raw: boolean): unknown;
	isRaw?: boolean;
}
export interface LineOutput {
	isTTY?: boolean;
	write(text: string, callback?: () => void): boolean;
}
export interface LineOptions {
	input: LineInput;
	output?: LineOutput;
	terminal?: boolean;
	prompt?: string;
	crlfDelay?: number;
	historySize?: number;
	history?: string[];
}

/** Shared by callback and promise questions, including the causal abort reason. */
export function abortError(signal: AbortSignal): Error {
	const error = codedError("ABORT_ERR", "The operation was aborted");
	error.name = "AbortError";
	Object.defineProperty(error, "cause", { value: signal.reason, configurable: true });
	return error;
}

type Answer = (line: string) => void;

/** A borrowed input stream framed into lines, optionally with a raw terminal editor. */
export class LineReader extends EventEmitter {
	readonly input: LineInput;
	readonly output?: LineOutput;
	readonly terminal: boolean;
	readonly history: string[];
	line = "";
	cursor = 0;
	closed = false;
	#prompt: string;
	#delay: number;
	#cr = -Infinity;
	#decoder = new StringDecoder("utf8");
	#historyLimit: number;
	#historyIndex = -1;
	#oldRaw = false;
	#escape = "";
	#answer?: Answer;
	#query?: string;
	#cancel?: () => void;
	#onData = (chunk: string | Uint8Array) => this.#consume(typeof chunk === "string" ? chunk : this.#decoder.write(chunk));
	#onEnd = () => {
		this.#consume(this.#decoder.end());
		if (this.line.length) this.#submit();
		this.close();
	};
	#onError = (error: unknown) => this.emit("error", error);

	constructor(input: LineOptions | LineInput, output?: LineOutput, _completer?: unknown, terminal?: boolean) {
		super();
		const opts: LineOptions = input && "input" in input ? input : { input, output, terminal };
		if (typeof opts.input?.on !== "function") throw invalidArgType("input", "Readable", opts.input);
		this.input = opts.input;
		this.output = opts.output;
		this.terminal = Boolean(opts.terminal ?? opts.output?.isTTY);
		this.#prompt = opts.prompt ?? "> ";
		this.#delay = Math.max(100, opts.crlfDelay ?? 100);
		this.history = opts.history ?? [];
		this.#historyLimit = opts.historySize ?? 30;
		if (this.terminal && this.input.setRawMode) {
			this.#oldRaw = Boolean(this.input.isRaw);
			this.input.setRawMode(true);
		}
		this.input.on("data", this.#onData);
		this.input.on("end", this.#onEnd);
		this.input.on("error", this.#onError);
		this.input.resume();
	}
	getPrompt(): string { return this.#prompt; }
	setPrompt(prompt: string): void { this.#prompt = prompt; }
	prompt(): void { this.resume(); this.output?.write(this.#prompt); }
	pause(): this { this.input.pause(); this.emit("pause"); return this; }
	resume(): this { this.input.resume(); return this; }
	close(): void {
		if (this.closed) return;
		this.closed = true;
		this.#cancel?.();
		this.#answer = undefined;
		this.#query = undefined;
		this.input.removeListener("data", this.#onData);
		this.input.removeListener("end", this.#onEnd);
		this.input.removeListener("error", this.#onError);
		this.input.pause();
		if (this.terminal) this.input.setRawMode?.(this.#oldRaw);
		this.emit("close");
	}
	[Symbol.dispose](): void { this.close(); }

	protected ask(query: string, signal: AbortSignal | undefined, answer: Answer, aborted?: (error: Error) => void): void {
		if (this.closed) throw codedError("ERR_USE_AFTER_CLOSE", "readline was closed");
		if (signal?.aborted) { aborted?.(abortError(signal)); return; }
		if (!this.#answer) {
			this.#answer = answer;
			this.#query = query;
			if (signal) {
				const abort = () => {
					this.#answer = undefined;
					this.#query = undefined;
					this.#cancel?.();
					this.line = ""; this.cursor = 0;
					this.output?.write("\r\n");
					aborted?.(abortError(signal));
				};
				signal.addEventListener("abort", abort, { once: true });
				this.#cancel = () => {signal.removeEventListener("abort", abort); this.#cancel = undefined;};
			}
		}
		this.resume();
		this.output?.write(this.#query ?? query);
	}

	#submit(): void {
		const line = this.line;
		this.line = ""; this.cursor = 0; this.#historyIndex = -1;
		if (this.terminal) {
			this.output?.write("\r\n");
			if (line && this.#historyLimit > 0 && line !== this.history[0]) {
				this.history.unshift(line); if (this.history.length > this.#historyLimit) this.history.pop();
			}
		}
		const answer = this.#answer;
		if (answer) { this.#cancel?.(); this.#answer = undefined; this.#query = undefined; answer(line); }
		else this.emit("line", line);
	}
	#redraw(): void {
		this.output?.write(`\r\x1b[2K${this.#query ?? this.#prompt}${this.line}`);
		if (this.cursor < this.line.length) this.output?.write(`\x1b[${this.line.length - this.cursor}D`);
	}
	#consume(text: string): void {
		if (this.terminal) this.#edit(text);
		else this.#frame(text);
	}
	/**
	 * Piped input: whole runs between line breaks at once. Growing `line` a code point at a
	 * time costs a fresh string, and a fresh UTF-16 length count, per character: quadratic
	 * in a long line with astral text, such as a JSONL record.
	 */
	#frame(text: string): void {
		const size = text.length;
		const next = (char: string, from: number) => {
			const at = text.indexOf(char, from);
			return at < 0 ? size : at;
		};
		let at = 0;
		let lf = -1;
		let cr = -1;
		while (at < size && !this.closed) {
			if (this.#cr !== -Infinity) {
				// The `\n` of a `\r\n` pair, possibly split across chunks.
				const paired = text.charCodeAt(at) === 10 && Date.now() - this.#cr <= this.#delay;
				this.#cr = -Infinity;
				if (paired) { at++; continue; }
			}
			// Each search runs once per break it finds, not once per line.
			if (lf < at) lf = next("\n", at);
			if (cr < at) cr = next("\r", at);
			const end = Math.min(lf, cr);
			this.line += text.slice(at, end);
			if (end === size) return;
			if (end === cr) this.#cr = Date.now();
			this.#submit();
			at = end + 1;
		}
	}
	#edit(text: string): void {
		for (const c of text) {
			if (this.closed) break;
			if (c === "\n" && this.#cr !== -Infinity && Date.now() - this.#cr <= this.#delay) { this.#cr = -Infinity; continue; }
			this.#cr = c === "\r" ? Date.now() : -Infinity;
			if (c === "\r" || c === "\n") { this.#submit(); continue; }
			if (this.terminal) {
				if (this.#escape || c === "\x1b") {
					this.#escape += c;
					if (this.#escape === "\x1b" || this.#escape === "\x1b[") continue;
					if (this.#escape === "\x1b[D") this.cursor = Math.max(0, this.cursor - 1);
					if (this.#escape === "\x1b[C") this.cursor = Math.min(this.line.length, this.cursor + 1);
					if (this.#escape === "\x1b[A" || this.#escape === "\x1b[B") {
						this.#historyIndex = Math.max(-1, Math.min(this.history.length - 1, this.#historyIndex + (c === "A" ? 1 : -1)));
						this.line = this.history[this.#historyIndex] ?? ""; this.cursor = this.line.length;
					}
					this.#escape = ""; this.#redraw(); continue;
				}
				if (c === "\x03") { if (!this.emit("SIGINT")) this.close(); continue; }
				if (c === "\x04" && this.line.length === 0) { this.close(); continue; }
				if (c === "\b" || c === "\x7f") {
					if (this.cursor) { this.line = this.line.slice(0, this.cursor - 1) + this.line.slice(this.cursor); this.cursor--; this.#redraw(); }
					continue;
				}
			}
			const atEnd = this.cursor === this.line.length;
			this.line = atEnd ? this.line + c : this.line.slice(0, this.cursor) + c + this.line.slice(this.cursor);
			this.cursor += c.length;
			if (this.terminal) { if (atEnd) this.output?.write(c); else this.#redraw(); }
		}
	}

	async *[Symbol.asyncIterator](): AsyncGenerator<string> {
		const lines: string[] = [];
		let wake: (() => void) | undefined;
		const done = () => wake?.();
		const line = (value: string) => { lines.push(value); done(); };
		this.on("line", line); this.on("close", done);
		try {
			while (!this.closed || lines.length) {
				if (lines.length) yield lines.shift()!;
				else {const gate = Promise.withResolvers<void>(); wake = gate.resolve; await gate.promise; wake = undefined;}
			}
		} finally { this.removeListener("line", line); this.removeListener("close", done); this.close(); }
	}
}
