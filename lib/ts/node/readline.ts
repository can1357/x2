// node:readline — callback questions, keypress events, and terminal cursor writes.
import { LineReader, type LineInput, type LineOptions, type LineOutput } from "internal:readline";
import { StringDecoder } from "node:string_decoder";
import * as promises from "node:readline/promises";

export { promises };

/** Callback form of line-oriented questions. */
export class Interface extends LineReader {
	question(query: string, options: {signal?: AbortSignal} | ((answer: string) => void), callback?: (answer: string) => void): void {
		const answer = typeof options === "function" ? options : callback;
		if (typeof answer === "function") this.ask(query, typeof options === "function" ? undefined : options?.signal, answer);
	}
}

/** Read lines without taking ownership of the supplied streams. */
export function createInterface(input: LineInput | LineOptions, output?: LineOutput, completer?: unknown, terminal?: boolean): Interface {
	return new Interface(input, output, completer, terminal);
}

export function cursorTo(stream: LineOutput, x: number, y?: number | (() => void), callback?: () => void): boolean {
	return typeof y === "number" ? stream.write(`\x1b[${y + 1};${x + 1}H`, callback) : stream.write(`\x1b[${x + 1}G`, y ?? callback);
}
export function moveCursor(stream: LineOutput, dx: number, dy: number, callback?: () => void): boolean {
	return stream.write((dx ? `\x1b[${Math.abs(dx)}${dx < 0 ? "D" : "C"}` : "") + (dy ? `\x1b[${Math.abs(dy)}${dy < 0 ? "A" : "B"}` : ""), callback);
}
export function clearLine(stream: LineOutput, dir: number, callback?: () => void): boolean { return stream.write(`\x1b[${dir < 0 ? 1 : dir > 0 ? 0 : 2}K`, callback); }
export function clearScreenDown(stream: LineOutput, callback?: () => void): boolean { return stream.write("\x1b[0J", callback); }

const readingKeys = new WeakSet<LineInput>();
const special: Record<string,string> = {"\r":"return", "\n":"enter", "\t":"tab", "\x7f":"backspace", "\b":"backspace", " ":"space", "\x1b[A":"up", "\x1b[B":"down", "\x1b[C":"right", "\x1b[D":"left", "\x1b[H":"home", "\x1b[F":"end", "\x1b[3~":"delete"};
/** Decode terminal input into keypress events without changing the stream encoding. */
export function emitKeypressEvents(input: LineInput): void {
	if (readingKeys.has(input)) return;
	readingKeys.add(input);
	const decoder = new StringDecoder("utf8");
	let pending = "";
	input.on("data", (chunk: string | Uint8Array) => {
		for (const ch of typeof chunk === "string" ? chunk : decoder.write(chunk)) {
			pending += ch;
			if (pending === "\x1b" || pending === "\x1b[" || /^\x1b\[[0-9;]+$/.test(pending)) continue;
			const sequence = pending;
			pending = "";
			const ctrl = sequence.length === 1 && !special[sequence] && sequence.charCodeAt(0) < 32;
			const meta = sequence.length > 1 && !sequence.startsWith("\x1b[") && sequence[0] === "\x1b";
			const name = special[sequence] ?? (ctrl ? String.fromCharCode(sequence.charCodeAt(0) + 96) : ch.toLowerCase());
			input.emit("keypress", sequence.length === 1 ? sequence : undefined, { sequence, name, ctrl, meta, shift: /[A-Z]/.test(ch) && sequence.length === 1 });
		}
	});
}

export default { Interface, createInterface, cursorTo, moveCursor, clearLine, clearScreenDown, emitKeypressEvents, promises };
