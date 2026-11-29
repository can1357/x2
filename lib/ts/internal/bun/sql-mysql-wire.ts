import { Buffer } from "node:buffer";
import type { Socket } from "node:net";
import { MySQLError } from "internal:bun/sql-shared";

export const MAX_FRAME = 0xffffff;
export const EMPTY = Buffer.alloc(0);

export function mysqlError(code: string, message: string): MySQLError {
	return new MySQLError(message, { code: `ERR_MYSQL_${code}` });
}

export class Packet {
	#at = 0;
	constructor(readonly bytes: Buffer) {}
	get remaining() { return this.bytes.length - this.#at; }
	take(length: number): Buffer {
		if (length > this.remaining) throw mysqlError("SHORT_READ", "Unexpected end of MySQL packet");
		const start = this.#at;
		this.#at += length;
		return this.bytes.subarray(start, this.#at);
	}
	skip(length: number): void { this.take(length); }
	u8(): number { return this.take(1)[0]; }
	u16(): number { return this.take(2).readUInt16LE(); }
	u24(): number { return this.take(3).readUIntLE(0, 3); }
	u32(): number { return this.take(4).readUInt32LE(); }
	u64(): bigint { return this.take(8).readBigUInt64LE(); }
	z(): Buffer {
		const end = this.bytes.indexOf(0, this.#at);
		if (end < 0) throw mysqlError("SHORT_READ", "Unterminated string in MySQL packet");
		const result = this.take(end - this.#at);
		this.#at++;
		return result;
	}
	lenInt(first = this.u8()): number | bigint {
		if (first < 0xfb) return first;
		if (first === 0xfc) return this.u16();
		if (first === 0xfd) return this.u24();
		if (first === 0xfe) return this.u64();
		throw mysqlError("INVALID_ENCODED_INTEGER", "Invalid length-encoded MySQL integer");
	}
	lenBytes(first?: number): Buffer {
		const length = this.lenInt(first);
		if (length > this.remaining) throw mysqlError("INVALID_ENCODED_LENGTH", "Invalid length-encoded MySQL string");
		return this.take(Number(length));
	}
	rest(): Buffer { return this.take(this.remaining); }
	end(): void {
		if (this.remaining) throw mysqlError("EXTRA_BYTES", "Unexpected trailing bytes in MySQL packet");
	}
}

export function lengthBytes(length: number): number {
	return length < 0xfb ? 1 : length < 0x10000 ? 3 : length <= MAX_FRAME ? 4 : 9;
}

export function writeLength(out: Buffer, length: number, at: number): number {
	switch (lengthBytes(length)) {
		case 1: out[at] = length; return at + 1;
		case 3: out[at] = 0xfc; return out.writeUInt16LE(length, at + 1);
		case 4: out[at] = 0xfd; return out.writeUIntLE(length, at + 1, 3);
		default: out[at] = 0xfe; return out.writeBigUInt64LE(BigInt(length), at + 1);
	}
}

export function serverError(packet: Buffer): MySQLError {
	const input = new Packet(packet);
	input.skip(1);
	const errno = input.u16();
	let sqlState: string | undefined;
	if (input.remaining >= 6 && packet[3] === 0x23) {
		input.skip(1);
		sqlState = input.take(5).toString();
	}
	return new MySQLError(input.rest().toString() || "MySQL error occurred", {
		code: errno === 1064 ? "ERR_MYSQL_SYNTAX_ERROR" : "ERR_MYSQL_SERVER_ERROR", errno, sqlState,
	});
}

function socketError(error: Error & { code?: string }): MySQLError {
	if (error instanceof MySQLError) return error;
	const code = error.code === "ECONNREFUSED" ? "CONNECTION_REFUSED" :
		error.code === "ETIMEDOUT" ? "CONNECTION_TIMEOUT" :
		error.code === "ENOTFOUND" || error.code === "EHOSTUNREACH" || error.code === "ENETUNREACH" ? "CONNECTION_FAILED" : "CONNECTION_CLOSED";
	return mysqlError(code, error.message);
}

export class Wire {
	#socket: Socket;
	#chunks: Buffer[] = [];
	#head = 0;
	#offset = 0;
	#length = 0;
	#sequence = 0;
	#wake?: () => void;
	#failure?: MySQLError;
	#observer?: (error: MySQLError) => void;
	#response = true; // The server speaks first.
	#unsolicitedLength?: number;

	constructor(socket: Socket) { this.#socket = socket; this.#attach(); }
	get failure() { return this.#failure; }
	#data = (chunk: Buffer) => {
		this.#chunks.push(chunk);
		this.#length += chunk.length;
		if (this.#response) this.#wake?.();
		else this.#unsolicited();
	};
	#error = (error: Error) => this.close(socketError(error));
	#end = () => {
		// A complete server error may arrive immediately before EOF; let the reader
		// consume packets that were already received before reporting the disconnect.
		this.#failure ??= mysqlError("CONNECTION_CLOSED", "MySQL connection closed");
		this.#wake?.();
		if (!this.#response) this.#report();
	};
	#attach(): void {
		this.#socket.on("error", this.#error);
		this.#socket.on("close", this.#end);
		this.#socket.on("end", this.#end);
		this.#socket.on("data", this.#data);
	}
	upgrade(wrap: (socket: Socket) => Socket): void {
		if (this.#failure) throw this.#failure;
		if (this.#length) throw mysqlError("UNEXPECTED_PACKET", "Unexpected plaintext in MySQL TLS handshake");
		const raw = this.#socket;
		raw.removeListener("data", this.#data);
		const tls = wrap(raw);
		raw.removeListener("error", this.#error);
		raw.removeListener("close", this.#end);
		raw.removeListener("end", this.#end);
		this.#socket = tls;
		this.#attach();
	}
	close(error?: MySQLError): void {
		this.#failure ??= error ?? mysqlError("CONNECTION_CLOSED", "MySQL connection closed");
		this.#chunks = [];
		this.#head = this.#offset = this.#length = 0;
		this.#unsolicitedLength = undefined;
		this.#wake?.();
		this.#socket.destroy();
		this.#report();
	}

	onDisconnect(observer?: (error: MySQLError) => void): void {
		this.#observer = observer;
		if (!this.#response) this.#report();
	}
	#report(): void {
		if (!this.#failure || !this.#observer) return;
		const observer = this.#observer;
		this.#observer = undefined;
		observer(this.#failure);
	}
	#unsolicited(): void {
		if (this.#unsolicitedLength === undefined) {
			if (this.#length < 4) return;
			const header = this.#take(4);
			if (header[3] !== 0) {
				this.close(mysqlError("UNEXPECTED_PACKET", "Unexpected MySQL response outside a command"));
				return;
			}
			this.#unsolicitedLength = header.readUIntLE(0, 3);
		}
		if (this.#length < this.#unsolicitedLength) return;
		const packet = this.#take(this.#unsolicitedLength);
		if (packet.length >= 3 && packet[0] === 0xff) {
			this.#failure = serverError(packet);
			this.close();
		} else this.close(mysqlError("UNEXPECTED_PACKET", "Unexpected MySQL response outside a command"));
	}
	finish(): void {
		this.#response = false;
		this.#unsolicited();
		this.#report();
	}

	async #available(length: number): Promise<void> {
		while (length > this.#length) {
			if (this.#failure) throw this.#failure;
			const { promise, resolve } = Promise.withResolvers<void>();
			this.#wake = resolve;
			await promise;
			this.#wake = undefined;
		}
	}
	#take(length: number): Buffer {
		if (length === 0) return EMPTY;
		if (length > this.#length) throw this.#failure;
		const first = this.#chunks[this.#head];
		const out = length <= first.length - this.#offset ? first.subarray(this.#offset, this.#offset + length) : Buffer.allocUnsafe(length);
		const copy = length > first.length - this.#offset;
		this.#length -= length;
		for (let at = 0; at < length;) {
			const chunk = this.#chunks[this.#head];
			const count = Math.min(chunk.length - this.#offset, length - at);
			if (copy) chunk.copy(out, at, this.#offset, this.#offset + count);
			at += count;
			this.#offset += count;
			if (this.#offset === chunk.length) { this.#chunks[this.#head++] = EMPTY; this.#offset = 0; }
		}
		if (this.#head === this.#chunks.length) { this.#chunks = []; this.#head = 0; }
		else if (this.#head > 32 && this.#head * 2 >= this.#chunks.length) {
			this.#chunks = this.#chunks.slice(this.#head); this.#head = 0;
		}
		return out;
	}
	async read(): Promise<Buffer> {
		let parts: Buffer[] | undefined;
		for (;;) {
			if (this.#length < 4) await this.#available(4);
			const header = this.#take(4);
			const length = header.readUIntLE(0, 3);
			const matches = header[3] === this.#nextSequence();
			if (!matches && header[3] !== 0) throw mysqlError("UNEXPECTED_PACKET", "Unexpected MySQL packet sequence number");
			if (this.#length < length) await this.#available(length);
			const data = this.#take(length);
			if (!matches) {
				// A server shutdown or idle timeout has a sequence of its own.
				if (data.length >= 3 && data[0] === 0xff) {
					const error = serverError(data);
					this.#failure = error;
					this.close();
					throw error;
				}
				throw mysqlError("UNEXPECTED_PACKET", "Unexpected MySQL packet sequence number");
			}
			if (length === MAX_FRAME) (parts ??= []).push(data);
			else if (parts) { parts.push(data); return Buffer.concat(parts); }
			else return data;
		}
	}
	#nextSequence(): number { return this.#sequence++ & 0xff; }
	send(payload: Buffer, command?: number, response = true): void {
		if (this.#failure) throw this.#failure;
		if (command !== undefined) {
			if (this.#length || this.#unsolicitedLength !== undefined) {
				const error = mysqlError("UNEXPECTED_PACKET", "Incomplete MySQL response outside a command");
				this.close(error);
				throw error;
			}
			this.#sequence = 0;
			this.#response = response;
		}
		const socket = this.#socket;
		const prefix = Number(command !== undefined);
		const total = payload.length + prefix;
		socket.cork();
		try {
			for (let start = 0; start <= total; start += MAX_FRAME) {
				const length = Math.min(MAX_FRAME, total - start);
				const withCommand = start === 0 && command !== undefined;
				const header = Buffer.allocUnsafe(withCommand ? 5 : 4);
				header.writeUIntLE(length, 0, 3);
				header[3] = this.#nextSequence();
				if (withCommand) header[4] = command;
				socket.write(header);
				const end = start + length - prefix;
				if (length > Number(withCommand)) socket.write(payload.subarray(Math.max(0, start - prefix), end));
				if (length < MAX_FRAME) break;
			}
		} finally { socket.uncork(); }
	}
	quit(): void {
		if (!this.#failure && !this.#length && this.#unsolicitedLength === undefined) {
			this.send(EMPTY, 1, false);
			this.#failure = mysqlError("CONNECTION_CLOSED", "MySQL connection closed");
			this.#wake?.();
			this.#socket.end();
		} else this.close();
	}
}
