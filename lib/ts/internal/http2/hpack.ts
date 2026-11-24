// internal:http2/hpack — HPACK header compression (RFC 7541).
//
// The decoder is the complete one — static and dynamic tables, dynamic table size
// updates and Huffman string literals — because a peer chooses freely among them. The
// encoder is deliberately the simplest legal one: literals without indexing, static-table
// name indexes and never Huffman, so a request's bytes are a pure function of its headers
// and no dynamic-table state has to be reasoned about across requests.
//
// Failure modes: a truncated integer or string, an index past both tables, an integer
// wider than 32 bits, a table size update above what this side advertised, and Huffman
// padding that is not the all-ones EOS prefix all throw `ERR_HTTP2_COMPRESSION_ERROR`,
// the code Node reports for a header block it cannot decompress.

import { Buffer } from "node:buffer";
import { ERROR_COMPRESSION_ERROR, DEFAULT_HEADER_TABLE_SIZE } from "internal:http2/constants";
import { protocolError } from "internal:http2/frames";

/** One header field: `[name, value]`, both latin1-decoded octet strings. */
export type HeaderPair = [string, string];

/** RFC 7541 Appendix A: the 61-entry static table, 1-based by position. */
const STATIC_TABLE: readonly HeaderPair[] = [
	[":authority", ""],
	[":method", "GET"],
	[":method", "POST"],
	[":path", "/"],
	[":path", "/index.html"],
	[":scheme", "http"],
	[":scheme", "https"],
	[":status", "200"],
	[":status", "204"],
	[":status", "206"],
	[":status", "304"],
	[":status", "400"],
	[":status", "404"],
	[":status", "500"],
	["accept-charset", ""],
	["accept-encoding", "gzip, deflate"],
	["accept-language", ""],
	["accept-ranges", ""],
	["accept", ""],
	["access-control-allow-origin", ""],
	["age", ""],
	["allow", ""],
	["authorization", ""],
	["cache-control", ""],
	["content-disposition", ""],
	["content-encoding", ""],
	["content-language", ""],
	["content-length", ""],
	["content-location", ""],
	["content-range", ""],
	["content-type", ""],
	["cookie", ""],
	["date", ""],
	["etag", ""],
	["expect", ""],
	["expires", ""],
	["from", ""],
	["host", ""],
	["if-match", ""],
	["if-modified-since", ""],
	["if-none-match", ""],
	["if-range", ""],
	["if-unmodified-since", ""],
	["last-modified", ""],
	["link", ""],
	["location", ""],
	["max-forwards", ""],
	["proxy-authenticate", ""],
	["proxy-authorization", ""],
	["range", ""],
	["referer", ""],
	["refresh", ""],
	["retry-after", ""],
	["server", ""],
	["set-cookie", ""],
	["strict-transport-security", ""],
	["transfer-encoding", ""],
	["user-agent", ""],
	["vary", ""],
	["via", ""],
	["www-authenticate", ""],
];

/** Name → the lowest static-table index carrying that name, for the encoder. */
const STATIC_NAME_INDEX: Record<string, number> = {};
for (let index = 0; index < STATIC_TABLE.length; index++) {
	const name = STATIC_TABLE[index][0];
	if (STATIC_NAME_INDEX[name] === undefined) STATIC_NAME_INDEX[name] = index + 1;
}

/** RFC 7541 Appendix B: the Huffman code of each of the 256 octets. */
const HUFFMAN_CODES: readonly number[] = [
	8184, 8388568, 268435426, 268435427, 268435428, 268435429, 268435430, 268435431,
	268435432, 16777194, 1073741820, 268435433, 268435434, 1073741821, 268435435, 268435436,
	268435437, 268435438, 268435439, 268435440, 268435441, 268435442, 1073741822, 268435443,
	268435444, 268435445, 268435446, 268435447, 268435448, 268435449, 268435450, 268435451,
	20, 1016, 1017, 4090, 8185, 21, 248, 2042,
	1018, 1019, 249, 2043, 250, 22, 23, 24,
	0, 1, 2, 25, 26, 27, 28, 29,
	30, 31, 92, 251, 32764, 32, 4091, 1020,
	8186, 33, 93, 94, 95, 96, 97, 98,
	99, 100, 101, 102, 103, 104, 105, 106,
	107, 108, 109, 110, 111, 112, 113, 114,
	252, 115, 253, 8187, 524272, 8188, 16380, 34,
	32765, 3, 35, 4, 36, 5, 37, 38,
	39, 6, 116, 117, 40, 41, 42, 7,
	43, 118, 44, 8, 9, 45, 119, 120,
	121, 122, 123, 32766, 2044, 16381, 8189, 268435452,
	1048550, 4194258, 1048551, 1048552, 4194259, 4194260, 4194261, 8388569,
	4194262, 8388570, 8388571, 8388572, 8388573, 8388574, 16777195, 8388575,
	16777196, 16777197, 4194263, 8388576, 16777198, 8388577, 8388578, 8388579,
	8388580, 2097116, 4194264, 8388581, 4194265, 8388582, 8388583, 16777199,
	4194266, 2097117, 1048553, 4194267, 4194268, 8388584, 8388585, 2097118,
	8388586, 4194269, 4194270, 16777200, 2097119, 4194271, 8388587, 8388588,
	2097120, 2097121, 4194272, 2097122, 8388589, 4194273, 8388590, 8388591,
	1048554, 4194274, 4194275, 4194276, 8388592, 4194277, 4194278, 8388593,
	67108832, 67108833, 1048555, 524273, 4194279, 8388594, 4194280, 33554412,
	67108834, 67108835, 67108836, 134217694, 134217695, 67108837, 16777201, 33554413,
	524274, 2097123, 67108838, 134217696, 134217697, 67108839, 134217698, 16777202,
	2097124, 2097125, 67108840, 67108841, 268435453, 134217699, 134217700, 134217701,
	1048556, 16777203, 1048557, 2097126, 4194281, 2097127, 2097128, 8388595,
	4194282, 4194283, 33554414, 33554415, 16777204, 16777205, 67108842, 8388596,
	67108843, 134217702, 67108844, 67108845, 134217703, 134217704, 134217705, 134217706,
	134217707, 268435454, 134217708, 134217709, 134217710, 134217711, 134217712, 67108846,
];

/** RFC 7541 Appendix B: the bit length of each octet's Huffman code. */
const HUFFMAN_CODE_LENGTHS: readonly number[] = [
	13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28,
	28, 28, 28, 28, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 28,
	6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6,
	5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10,
	13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
	7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6,
	15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5,
	6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28,
	20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23, 23, 23, 24, 23,
	24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24,
	22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23,
	21, 21, 22, 21, 23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23,
	26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25,
	19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27,
	20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23,
	26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26,
];

/** A Huffman decoding table: `left`/`right` are child node indexes, `symbol` a leaf's octet. */
interface HuffmanTree {
	left: Int32Array;
	right: Int32Array;
	symbol: Int32Array;
}

/** Builds the prefix tree from the code table once; 256 leaves and their internal nodes fit. */
function buildHuffmanTree(): HuffmanTree {
	const left = new Int32Array(600).fill(-1);
	const right = new Int32Array(600).fill(-1);
	const symbol = new Int32Array(600).fill(-1);
	let nodes = 1;
	for (let octet = 0; octet < 256; octet++) {
		let node = 0;
		for (let bit = HUFFMAN_CODE_LENGTHS[octet] - 1; bit >= 0; bit--) {
			const branch = (HUFFMAN_CODES[octet] >>> bit) & 1;
			const children = branch === 1 ? right : left;
			if (children[node] === -1) children[node] = nodes++;
			node = children[node];
		}
		symbol[node] = octet;
	}
	return { left, right, symbol };
}

const HUFFMAN_TREE: HuffmanTree = buildHuffmanTree();

/** Decodes a Huffman-coded string (RFC 7541 §5.2), rejecting padding that is not all ones. */
function huffmanDecode(bytes: Buffer): Buffer {
	const { left, right, symbol } = HUFFMAN_TREE;
	// The shortest code is five bits, so eight input bits decode to at most 8/5 octets.
	const out = Buffer.allocUnsafe(Math.ceil((bytes.length * 8) / 5));
	let length = 0;
	let node = 0;
	let bits = 0;
	let padding = 0;
	for (const byte of bytes) {
		for (let bit = 7; bit >= 0; bit--) {
			node = ((byte >>> bit) & 1) === 1 ? right[node] : left[node];
			bits++;
			if (symbol[node] !== -1) {
				out[length++] = symbol[node];
				node = 0;
				bits = 0;
				padding = 0;
			} else {
				padding = padding * 2 + ((byte >>> bit) & 1);
			}
		}
	}
	if (node !== 0 && padding !== (1 << bits) - 1) throw compressionError("invalid Huffman padding");
	return out.subarray(0, length);
}

/**
 * The error a header block that does not decompress produces. Node reports these as
 * `ERR_HTTP2_ERROR`/"Protocol error"; the message names the specific fault and the code
 * asked for is COMPRESSION_ERROR, which RFC 9113 §4.3 requires of the GOAWAY.
 */
function compressionError(message: string): Error {
	return protocolError(`Protocol error (HPACK: ${message})`, ERROR_COMPRESSION_ERROR);
}

/** Decodes a peer's header blocks, tracking the dynamic table they index into. */
export class HpackDecoder {
	/** Dynamic table entries, newest first, so index 62 is `#dynamic[0]`. */
	#dynamic: HeaderPair[] = [];
	/** The dynamic table's current size in bytes (RFC 7541 §4.1). */
	#size = 0;
	/** The table size the peer's latest update selected. */
	#maxSize: number;
	/** The largest size this side advertised; a bigger update is a compression error. */
	#allowedMaxSize: number;

	/**
	 * Creates a decoder whose `#allowedMaxSize` is `maxTableSize`: the value this side
	 * advertised in SETTINGS_HEADER_TABLE_SIZE, and the ceiling a peer's size update may
	 * not exceed.
	 */
	constructor(maxTableSize: number = DEFAULT_HEADER_TABLE_SIZE) {
		this.#maxSize = maxTableSize;
		this.#allowedMaxSize = maxTableSize;
	}

	/** Decodes one header block, applying its table updates, into `[name, value]` pairs. */
	decode(block: Buffer): HeaderPair[] {
		const fields: HeaderPair[] = [];
		let at = 0;
		/** Reads the HPACK integer whose prefix occupies `prefix` bits, advancing `at`. */
		const readInteger = (prefix: number): number => {
			let value = block[at] & (0xff >>> (8 - prefix));
			at++;
			if (value < (1 << prefix) - 1) return value;
			let shift = 0;
			for (;;) {
				if (at >= block.length) throw compressionError("truncated integer");
				const byte = block[at++];
				value += (byte & 0x7f) * 2 ** shift;
				if (value > 0xffffffff) throw compressionError("integer overflow");
				if ((byte & 0x80) === 0) return value;
				shift += 7;
				if (shift > 28) throw compressionError("integer overflow");
			}
		};
		/** Reads the string literal at `at`, Huffman or literal, advancing `at` past it. */
		const readString = (): string => {
			const huffman = (block[at] & 0x80) !== 0;
			const length = readInteger(7);
			if (at + length > block.length) throw compressionError("truncated string");
			const bytes = block.subarray(at, at + length);
			at += length;
			return (huffman ? huffmanDecode(bytes) : bytes).toString("latin1");
		};
		while (at < block.length) {
			const first = block[at];
			if ((first & 0x80) !== 0) {
				const entry = this.#at(readInteger(7));
				fields.push([entry[0], entry[1]]);
				continue;
			}
			// `01xxxxxx` is a literal with a six-bit name index, added to the dynamic table.
			if ((first & 0x40) !== 0) {
				const nameIndex = readInteger(6);
				const name = nameIndex === 0 ? readString() : this.#at(nameIndex)[0];
				const value = readString();
				this.#add(name, value);
				fields.push([name, value]);
				continue;
			}
			// `001xxxxx` is a dynamic table size update, bounded by what this side advertised.
			if ((first & 0x20) !== 0) {
				const size = readInteger(5);
				if (size > this.#allowedMaxSize) throw compressionError(`table size update to ${size}`);
				this.#maxSize = size;
				this.#evict();
				continue;
			}
			// `0000xxxx` and `0001xxxx`: literals that leave the dynamic table alone.
			const nameIndex = readInteger(4);
			const name = nameIndex === 0 ? readString() : this.#at(nameIndex)[0];
			const value = readString();
			fields.push([name, value]);
		}
		return fields;
	}

	/** The static or dynamic table entry `index` (1-based) names. */
	#at(index: number): HeaderPair {
		if (index === 0) throw compressionError("index 0 is not an entry");
		const entry = STATIC_TABLE[index - 1] ?? this.#dynamic[index - STATIC_TABLE.length - 1];
		if (entry === undefined) throw compressionError(`index ${index} is out of range`);
		return entry;
	}

	/** Adds an entry to the dynamic table, evicting from the oldest end as needed. */
	#add(name: string, value: string): void {
		this.#dynamic.unshift([name, value]);
		this.#size += name.length + value.length + 32;
		this.#evict();
	}

	/** Drops the oldest entries until the table fits its selected size. */
	#evict(): void {
		while (this.#size > this.#maxSize && this.#dynamic.length > 0) {
			const [name, value] = this.#dynamic.pop() as HeaderPair;
			this.#size -= name.length + value.length + 32;
		}
	}
}

/**
 * Encodes one header block: literals without indexing, static-table name indexes and never
 * Huffman, so the bytes are a pure function of `headers`. Names in `neverIndex` (the
 * caller's `http2.sensitiveHeaders` list) use the never-indexed representation. Pseudo
 * headers must already come first; the caller builds the list.
 */
export function encodeHeaderFields(headers: readonly HeaderPair[], neverIndex: readonly string[] = []): Buffer {
	let capacity = 0;
	for (const [name, value] of headers) capacity += name.length + Buffer.byteLength(value, "utf8") + 8;
	const out = Buffer.allocUnsafe(capacity);
	const sensitive = new Set(neverIndex);
	let at = 0;
	/** Writes an HPACK integer with `pattern` in the unused high bits of the first byte. */
	const writeInteger = (pattern: number, value: number, prefix: number): void => {
		const limit = (1 << prefix) - 1;
		if (value < limit) {
			out[at++] = pattern | value;
			return;
		}
		out[at++] = pattern | limit;
		value -= limit;
		while (value >= 128) {
			out[at++] = (value & 0x7f) | 0x80;
			value >>>= 7;
		}
		out[at++] = value;
	};
	/** Writes a string literal: its length with the Huffman bit clear, then the octets. */
	const writeString = (bytes: Buffer): void => {
		writeInteger(0, bytes.length, 7);
		bytes.copy(out, at);
		at += bytes.length;
	};
	for (const [rawName, rawValue] of headers) {
		const name = rawName.toLowerCase();
		const index = STATIC_NAME_INDEX[name];
		const pattern = sensitive.has(name) ? 0x10 : 0x00;
		if (index === undefined) {
			writeInteger(pattern, 0, 4);
			writeString(Buffer.from(name, "latin1"));
		} else {
			writeInteger(pattern, index, 4);
		}
		writeString(Buffer.from(rawValue, "utf8"));
	}
	return out.subarray(0, at);
}
