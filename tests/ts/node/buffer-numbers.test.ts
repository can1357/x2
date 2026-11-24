// Oracle: `node --no-warnings buffer-numbers.test.ts` and `x2 buffer-numbers.test.ts` print the same stdout.
import { Buffer } from "node:buffer";

/** Calls `method` on `buf` with loosely typed arguments, printing its result or its error. */
function attempt(label: string, buf: Buffer, method: string, ...args: unknown[]): void {
	const fn: unknown = Reflect.get(buf, method);
	if (typeof fn !== "function") {
		console.log(label, "missing", method);
		return;
	}
	try {
		const result: unknown = fn.apply(buf, args);
		console.log(label, typeof result === "bigint" ? `${result}n` : result === buf ? buf.toString("hex") : result);
	} catch (error) {
		if (!(error instanceof Error)) throw error;
		console.log(label, "throws", error.name, "code" in error ? error.code : undefined, error.message);
	}
}

const bytes = Buffer.from([0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0xff, 0x80, 0x7f, 0x00]);
for (const method of ["readUInt8", "readInt8", "readUInt16LE", "readUInt16BE", "readInt16LE", "readInt16BE", "readUInt32LE", "readUInt32BE", "readInt32LE", "readInt32BE", "readFloatLE", "readFloatBE", "readDoubleLE", "readDoubleBE", "readBigUInt64LE", "readBigUInt64BE", "readBigInt64LE", "readBigInt64BE"]) {
	for (const offset of [0, 4, 8]) attempt(`${method}(${offset})`, bytes, method, offset);
}
for (const width of [1, 2, 3, 4, 5, 6]) {
	for (const method of ["readUIntLE", "readUIntBE", "readIntLE", "readIntBE"]) attempt(`${method}(6, ${width})`, bytes, method, 6, width);
}

// Offsets and widths out of range or of the wrong type.
attempt("readUInt8(12)", bytes, "readUInt8", 12);
attempt("readUInt16LE(11)", bytes, "readUInt16LE", 11);
attempt("readUInt32LE(-1)", bytes, "readUInt32LE", -1);
attempt("readUInt32LE(1.5)", bytes, "readUInt32LE", 1.5);
attempt("readUInt32LE('1')", bytes, "readUInt32LE", "1");
attempt("readUInt32LE(NaN)", bytes, "readUInt32LE", Number.NaN);
attempt("readDoubleLE(5)", bytes, "readDoubleLE", 5);
attempt("short readDoubleLE", Buffer.alloc(4), "readDoubleLE", 0);
attempt("readUIntLE()", bytes, "readUIntLE");
attempt("readUIntLE(0, 7)", bytes, "readUIntLE", 0, 7);
attempt("readIntBE(0, 0)", bytes, "readIntBE", 0, 0);
attempt("readIntBE(0, '2')", bytes, "readIntBE", 0, "2");
attempt("readBigInt64LE(5)", bytes, "readBigInt64LE", 5);

// Writes return the end offset; the bytes show the encoding.
const writes: [string, unknown[]][] = [
	["writeUInt8", [0xab, 1]],
	["writeInt8", [-2, 1]],
	["writeUInt16LE", [0xbeef, 1]],
	["writeUInt16BE", [0xbeef, 1]],
	["writeInt16LE", [-2, 1]],
	["writeInt16BE", [-1.5, 1]],
	["writeUInt32LE", [0xdeadbeef, 0]],
	["writeUInt32BE", [0xdeadbeef, 0]],
	["writeInt32LE", [-123456789, 0]],
	["writeInt32BE", [-123456789, 0]],
	["writeUIntLE", [0x123456789a, 0, 5]],
	["writeUIntBE", [0x123456789abc, 0, 6]],
	["writeIntLE", [-0x123456789a, 0, 5]],
	["writeIntBE", [-2, 0, 6]],
	["writeIntLE", [-1, 2, 3]],
	["writeFloatLE", [1.5, 0]],
	["writeFloatBE", [-0.1, 0]],
	["writeDoubleLE", [Math.PI, 0]],
	["writeDoubleBE", [-1e300, 0]],
	["writeBigUInt64LE", [0x0102030405060708n, 0]],
	["writeBigUInt64BE", [0xfedcba9876543210n, 0]],
	["writeBigInt64LE", [-2n, 0]],
	["writeBigInt64BE", [-0x123456789n, 0]],
	["writeUint16LE", [258, 0]],
	["writeBigUint64BE", [1n, 0]],
];
for (const [method, args] of writes) {
	const buf = Buffer.alloc(9);
	attempt(`${method}(${args.map(String).join(", ")})`, buf, method, ...args);
	console.log("  ", buf.toString("hex"));
}

// Values and offsets a write rejects.
attempt("writeUInt8(256)", Buffer.alloc(2), "writeUInt8", 256);
attempt("writeInt8(-129)", Buffer.alloc(2), "writeInt8", -129);
attempt("writeUInt16LE(65536)", Buffer.alloc(2), "writeUInt16LE", 65536);
attempt("writeInt32BE(2 ** 31)", Buffer.alloc(4), "writeInt32BE", 2 ** 31);
attempt("writeUInt32LE(-1)", Buffer.alloc(4), "writeUInt32LE", -1);
attempt("writeUIntLE(2 ** 40, 0, 5)", Buffer.alloc(8), "writeUIntLE", 2 ** 40, 0, 5);
attempt("writeIntBE(2 ** 47, 0, 6)", Buffer.alloc(8), "writeIntBE", 2 ** 47, 0, 6);
attempt("writeBigUInt64LE(-1n)", Buffer.alloc(8), "writeBigUInt64LE", -1n);
attempt("writeBigInt64LE(2n ** 63n)", Buffer.alloc(8), "writeBigInt64LE", 2n ** 63n);
attempt("writeUInt16LE(1, 1)", Buffer.alloc(2), "writeUInt16LE", 1, 1);
attempt("writeUInt8(1, 'x')", Buffer.alloc(2), "writeUInt8", 1, "x");
attempt("writeUInt8(300, 'x')", Buffer.alloc(2), "writeUInt8", 300, "x");
attempt("writeUIntLE(1, 0, 9)", Buffer.alloc(8), "writeUIntLE", 1, 0, 9);
attempt("writeDoubleLE(1, 1)", Buffer.alloc(8), "writeDoubleLE", 1, 1);
attempt("writeUInt8 NaN", Buffer.alloc(1), "writeUInt8", Number.NaN);

// Swaps reverse each group in place.
attempt("swap16", Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]), "swap16");
attempt("swap32", Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]), "swap32");
attempt("swap64", Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]), "swap64");
attempt("swap32 odd", Buffer.from([1, 2, 3]), "swap32");

const proto = Buffer.prototype;
console.log(proto.readUint16LE === proto.readUInt16LE, proto.writeBigUint64LE === proto.writeBigUInt64LE, proto.readUInt8.name, Object.keys(proto).includes("readDoubleBE"));

// A hot loop round-trips through every width.
let sum = 0;
const scratch = Buffer.alloc(16);
for (let i = 0; i < 3000; i++) {
	scratch.writeUInt32BE(i * 7919, 0);
	scratch.writeInt16LE(-i, 4);
	scratch.writeDoubleBE(i / 3, 6);
	sum += scratch.readUInt32BE(0) + scratch.readInt16LE(4) + Math.round(scratch.readDoubleBE(6)) + scratch.readUIntBE(1, 3);
}
console.log("hot", sum);
