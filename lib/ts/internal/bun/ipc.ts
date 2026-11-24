// internal:bun/ipc — the IPC channel of `Bun.spawn({ ipc })` and of a child started with one
// (`process.send`), over a stream socket (src/runtime/ipc.rs at bun-v1.4.4).
//
// Wire formats:
// - `json` (Node's): one `JSON.stringify(message)` per line; an internal message is the
//   line prefixed with byte 2.
// - `advanced`: `[type u8][length u32 LE][payload]`, payload the JSC structured-clone bytes of
//   `internal:serialize`; type 1 is the version packet (payload-less, length = version 2),
//   2 a message, 3 an internal message, 4 a message whose Buffers are restored on receipt
//   (`[message, buffers]` envelope, `internal/serialization_buffers`). The sender opens with
//   the version packet.
// The channel is a libuv pipe (ADR 0202) read through `uv_read_start` and written through
// `uv_try_write`, with the rest queued in a `uv_write` while the pipe is full; a send the pipe
// cannot take now stays queued (`send` returns false) and goes out when it drains. When the
// peer goes away the sends still queued fail with `EPIPE`, as Node's do.

import * as io from "internal:spawn";
import * as errno from "py:errno";
import { nextTick } from "internal:loop";
import { Buffer } from "node:buffer";
import { deserialize, serialize } from "internal:serialize";
import { codedError } from "internal:errors";
import { systemError } from "internal:bun/errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export type Mode = "json" | "advanced";

const EAGAIN: number = errno.EAGAIN;
const EPIPE: number = errno.EPIPE;
const VERSION = 2;
const T_VERSION = 1;
const T_MESSAGE = 2;
const T_INTERNAL = 3;
const T_BUFFERS = 4;

interface Outgoing {
	bytes: Uint8Array;
	callback: ((error: Error | null) => void) | null;
}

export interface ChannelHooks {
	/** A message arrived (`internal`: a cluster/handle control message). */
	message(message: unknown, internal: boolean): void;
	/** The channel closed (the peer went away, or `disconnect()`). */
	close(): void;
}

/** The `[message, buffers]` envelope when `value` holds Buffers, else null. */
function tagBuffers(value: unknown): [unknown, unknown[]] | null {
	let buffers: unknown[] | null = null;
	const visited = new Set<object>();
	const stack: unknown[] = [value];
	while (stack.length !== 0) {
		const current = stack.pop();
		if (current === null || typeof current !== "object") continue;
		if (visited.has(current)) continue;
		visited.add(current);
		if (ArrayBuffer.isView(current)) {
			if (Buffer.isBuffer(current)) (buffers ??= []).push(current);
			continue;
		}
		if (current instanceof Map) {
			current.forEach((entry, key) => stack.push(key, entry));
			continue;
		}
		if (current instanceof Set) {
			current.forEach(entry => stack.push(entry));
			continue;
		}
		for (const key in current) {
			if (!Object.hasOwn(current, key)) continue;
			const desc = Object.getOwnPropertyDescriptor(current, key);
			if (desc && Object.prototype.hasOwnProperty.call(desc, "value")) stack.push(desc.value);
		}
	}
	return buffers === null ? null : [value, buffers];
}

/** The message inside a received `[message, buffers]` envelope, its Buffers restored. */
function restoreBuffers(envelope: unknown): unknown {
	if (!Array.isArray(envelope) || envelope.length !== 2 || !Array.isArray(envelope[1])) {
		throw new Error("failed to parse serialized buffer envelope");
	}
	const buffers = envelope[1];
	for (const buffer of buffers) {
		if (!(buffer instanceof Uint8Array)) throw new Error("failed to parse serialized buffer envelope");
	}
	for (const buffer of buffers) Object.setPrototypeOf(buffer, Buffer.prototype);
	return envelope[0];
}

function header(type: number, length: number): Uint8Array {
	const bytes = new Uint8Array(5);
	bytes[0] = type;
	new DataView(bytes.buffer).setUint32(1, length, true);
	return bytes;
}

/** Encodes one message in `mode`. */
function encode(mode: Mode, message: unknown, internal: boolean): Uint8Array {
	if (mode === "json") {
		const text = JSON.stringify(message);
		if (text === undefined) throw new TypeError("process.send() failed");
		const line = Buffer.from(`${internal ? "\u0002" : ""}${text}\n`, "utf8");
		return line;
	}
	let type = internal ? T_INTERNAL : T_MESSAGE;
	let value = message;
	if (!internal) {
		const tagged = tagBuffers(message);
		if (tagged !== null) {
			value = tagged;
			type = T_BUFFERS;
		}
	}
	const payload: Uint8Array = serialize(value);
	const out = new Uint8Array(5 + payload.length);
	out.set(header(type, payload.length), 0);
	out.set(payload, 5);
	return out;
}

export class IpcChannel {
	#handle: number;
	#mode: Mode;
	#hooks: ChannelHooks;
	#input: Uint8Array = new Uint8Array(0);
	#output: Outgoing[] = [];
	#offset = 0;
	#connected = true;
	#closing = false;
	#refed = true;
	/** A queued pipe write is in flight waiting for the pipe. */
	#writing = false;

	constructor(handle: number, mode: Mode, hooks: ChannelHooks) {
		this.#handle = handle;
		this.#mode = mode;
		this.#hooks = hooks;
		io.pipeRead(handle, (chunk: Uint8Array | number | null) => this.#onChunk(chunk));
		if (mode === "advanced") this.#queue({ bytes: header(T_VERSION, VERSION), callback: null });
	}

	get connected(): boolean {
		return this.#connected;
	}

	get mode(): Mode {
		return this.#mode;
	}

	/** Serializes and queues `message`: true when it went out at once, false when queued. */
	send(message: unknown, internal: boolean, callback: ((error: Error | null) => void) | null): boolean {
		const bytes = encode(this.#mode, message, internal);
		return this.#queue({ bytes, callback });
	}

	/** Closes the channel once the queued messages are written. */
	disconnect(): void {
		if (!this.#connected || this.#closing) return;
		this.#closing = true;
		if (this.#output.length === 0 && !this.#writing) this.#close();
	}

	ref(): void {
		this.#refed = true;
		if (this.#connected) io.pipeRef(this.#handle, true);
	}

	unref(): void {
		this.#refed = false;
		if (this.#connected) io.pipeRef(this.#handle, false);
	}

	hasRef(): boolean {
		return this.#connected && this.#refed;
	}

	#queue(item: Outgoing): boolean {
		this.#output.push(item);
		if (this.#output.length > 1) return false;
		this.#flush();
		return this.#output.length === 0 && !this.#writing;
	}

	#flush(): void {
		while (this.#output.length > 0 && this.#connected && !this.#writing) {
			const item = this.#output[0];
			const written: number = io.pipeWrite(this.#handle, item.bytes, this.#offset);
			if (written < 0) {
				if (-written === EAGAIN) {
					this.#writing = true;
					io.pipeWriteAsync(this.#handle, item.bytes.subarray(this.#offset), 0, (n: number) => this.#onWrote(n));
					return;
				}
				this.#fail(systemError(-written, "write"));
				return;
			}
			this.#offset += written;
			if (written === 0) return;
			if (this.#offset < item.bytes.length) continue;
			this.#output.shift();
			this.#offset = 0;
			const callback = item.callback;
			if (callback !== null) nextTick(callback, null);
		}
		if (!this.#connected) return;
		if (this.#closing && !this.#writing) this.#close();
	}

	/** A queued write finished: carry on and, if asked, close the drained channel. */
	#onWrote(written: number): void {
		this.#writing = false;
		if (!this.#connected) return;
		if (written < 0) {
			this.#fail(systemError(-written, "write"));
			return;
		}
		this.#offset += written;
		const item = this.#output[0];
		if (item !== undefined && this.#offset >= item.bytes.length) {
			this.#output.shift();
			this.#offset = 0;
			const callback = item.callback;
			if (callback !== null) nextTick(callback, null);
		}
		this.#flush();
	}

	/** One read report: bytes, end of file (`null`) or a negative errno. */
	#onChunk(chunk: Uint8Array | number | null): void {
		if (!this.#connected) return;
		if (typeof chunk === "number") {
			this.#peerClosed();
			return;
		}
		if (chunk === null) {
			this.#decode();
			this.#peerClosed();
			return;
		}
		const joined = new Uint8Array(this.#input.length + chunk.length);
		joined.set(this.#input, 0);
		joined.set(chunk, this.#input.length);
		this.#input = joined;
		this.#decode();
	}

	/** Delivers every complete message in the input buffer. */
	#decode(): void {
		let start = 0;
		const data = this.#input;
		while (this.#connected) {
			if (this.#mode === "json") {
				const end = data.indexOf(10, start);
				if (end < 0) break;
				let line = data.subarray(start, end);
				start = end + 1;
				let internal = false;
				if (line[0] === 2) {
					internal = true;
					line = line.subarray(1);
				}
				if (line.length === 0) continue;
				let message: unknown;
				try {
					message = JSON.parse(Buffer.from(line.buffer, line.byteOffset, line.length).toString("utf8"));
				} catch {
					continue;
				}
				this.#hooks.message(message, internal);
				continue;
			}
			if (data.length - start < 5) break;
			const type = data[start];
			const length = new DataView(data.buffer, data.byteOffset + start + 1, 4).getUint32(0, true);
			if (type === T_VERSION) {
				start += 5;
				continue;
			}
			if (type !== T_MESSAGE && type !== T_INTERNAL && type !== T_BUFFERS) {
				this.#close();
				return;
			}
			if (data.length - start - 5 < length) break;
			const payload = data.slice(start + 5, start + 5 + length);
			start += 5 + length;
			let message: unknown = deserialize(payload);
			if (type === T_BUFFERS) message = restoreBuffers(message);
			this.#hooks.message(message, type === T_INTERNAL);
		}
		this.#input = start === 0 ? data : data.slice(start);
	}

	/**
	 * The peer went away: the sends still queued can never go out and fail as Node's do
	 * once their write meets the closed socket (`EPIPE`), whichever readiness is seen first.
	 */
	#peerClosed(): void {
		this.#fail(systemError(EPIPE, "write"));
	}

	#fail(error: Error): void {
		this.#writing = false;
		const pending = this.#output;
		this.#output = [];
		for (const item of pending) {
			if (item.callback !== null) nextTick(item.callback, error);
		}
		this.#close();
	}

	#close(): void {
		if (!this.#connected) return;
		this.#connected = false;
		io.pipeReadStop(this.#handle);
		io.pipeClose(this.#handle);
		this.#hooks.close();
	}
}

/** The channel over an inherited descriptor (`NODE_CHANNEL_FD`): wraps it in a libuv pipe. */
export function channelFromFd(fd: number, mode: Mode, hooks: ChannelHooks): IpcChannel {
	return new IpcChannel(io.pipeOpen(fd, true), mode, hooks);
}

/** `ERR_IPC_CHANNEL_CLOSED` with `message`. */
export function channelClosed(message: string): Error {
	return codedError("ERR_IPC_CHANNEL_CLOSED", message, Error);
}

/**
 * Validates `send(message, handle, options, callback)`'s arguments as Bun's `do_send`:
 * `[message, internal, callback]`. This transport does not pass descriptors (no
 * `SCM_RIGHTS`), so any handle is refused: `ERR_INVALID_HANDLE_TYPE`.
 */
export function sendArguments(args: Dynamic[]): [unknown, boolean, ((error: Error | null) => void) | null] {
	let [message, handle, options, callback] = args;
	let internal = false;
	if (typeof handle === "function") {
		callback = handle;
		handle = undefined;
	} else if (typeof options === "function") {
		callback = options;
	} else if (options !== undefined) {
		if (options === null || typeof options !== "object") {
			throw codedError("ERR_INVALID_ARG_TYPE", `The "options" argument must be of type object. Received ${options === null ? "null" : `type ${typeof options} (${String(options)})`}`, TypeError);
		}
		if (options.internal) internal = true;
	}
	if (handle !== undefined && handle !== null) throw codedError("ERR_INVALID_HANDLE_TYPE", "This handle type cannot be sent", TypeError);
	return [message, internal, typeof callback === "function" ? callback : null];
}

/** Checks a message as `do_send` does: `undefined` is missing, a symbol, bigint or function invalid. */
export function validateMessage(message: unknown): void {
	if (message === undefined) throw codedError("ERR_MISSING_ARGS", 'The "message" argument must be specified', TypeError);
	const type = typeof message;
	if (type !== "string" && type !== "object" && type !== "number" && type !== "boolean") {
		throw codedError(
			"ERR_INVALID_ARG_TYPE",
			`The "message" argument must be one of type string, object, number, or boolean. Received ${type === "function" ? `function ${(message as Dynamic).name}` : `type ${type} (${String(message)})`}`,
			TypeError,
		);
	}
}

export default { IpcChannel, channelFromFd, channelClosed, sendArguments, validateMessage };
