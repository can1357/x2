// Bun’s non-cryptographic content hashes. All multibyte words are little-endian.
import * as binascii from "py:binascii";
import { wyhash as nativeWyhash } from "internal:runtime";
import { blobBytesSync, blobInternal } from "internal:blob";
import { ObjectAssign } from "internal:primordials";

const MASK = 0xffffffffffffffffn;

function bytesOf(input: unknown): Uint8Array {
    if (input == null) throw new TypeError("data must be a string, ArrayBuffer, ArrayBufferView or Blob");
    if (ArrayBuffer.isView(input)) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    if (input instanceof ArrayBuffer || input instanceof SharedArrayBuffer) return new Uint8Array(input);
    const blob = blobInternal(input);
    if (blob) {
        const bytes = blobBytesSync(blob);
        if (bytes === null) throw new TypeError("File blob cannot be used here");
        return bytes;
    }
    return new TextEncoder().encode(`${input}`);
}

function seed64(value: unknown): bigint {
    if (typeof value === "bigint") return value & MASK;
    if (typeof value !== "number" || Number.isNaN(value) || value === -Infinity) return 0n;
    if (value >= 2 ** 64) return MASK;
    return BigInt(Math.trunc(value)) & MASK;
}

function wyhash(input: unknown, seed: unknown = 0): bigint {
    return nativeWyhash(typeof input === "string" ? input : bytesOf(input), seed64(seed));
}

const P1 = 0x9e3779b185ebca87n, P2 = 0xc2b2ae3d27d4eb4fn, P3 = 0x165667b19e3779f9n;
const P4 = 0x85ebca77c2b2ae63n, P5 = 0x27d4eb2f165667c5n;

function rotl64(n: bigint, bits: bigint): bigint {
    n &= MASK;
    return ((n << bits) | (n >> (64n - bits))) & MASK;
}

function round64(acc: bigint, word: bigint): bigint {
    return (rotl64(acc + word * P2, 31n) * P1) & MASK;
}

function xxHash64(input: unknown, seed: unknown = 0): bigint {
    return xx64(bytesOf(input), seed64(seed), false);
}

/** XXH64 over the little-endian u64 size and the payload, without copying the payload. */
export function buildContentHash(bytes: Uint8Array): bigint {
    return xx64(bytes, 0n, true);
}

function xx64(bytes: Uint8Array, s: bigint, prefixed: boolean): bigint {
    const data = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const length = bytes.length + (prefixed ? 8 : 0);
    let h = s + P5, i = 0;
    if (length >= 32) {
        const lanes = [s + P1 + P2, s + P2, s, s - P1];
        if (prefixed) {
            lanes[0] = round64(lanes[0], BigInt(bytes.length));
            for (let lane = 1; lane < 4; lane++, i += 8) lanes[lane] = round64(lanes[lane], data.getBigUint64(i, true));
        }
        while (i + 32 <= bytes.length) {
            for (let lane = 0; lane < 4; lane++, i += 8) lanes[lane] = round64(lanes[lane], data.getBigUint64(i, true));
        }
        h = rotl64(lanes[0], 1n) + rotl64(lanes[1], 7n) + rotl64(lanes[2], 12n) + rotl64(lanes[3], 18n);
        for (const lane of lanes) h = ((h ^ round64(0n, lane)) * P1 + P4) & MASK;
    }
    h = (h + BigInt(length)) & MASK;
    if (prefixed && length < 32) h = (rotl64(h ^ round64(0n, BigInt(bytes.length)), 27n) * P1 + P4) & MASK;
    for (; i + 8 <= bytes.length; i += 8) h = (rotl64(h ^ round64(0n, data.getBigUint64(i, true)), 27n) * P1 + P4) & MASK;
    if (i + 4 <= bytes.length) {
        h = (rotl64(h ^ (BigInt(data.getUint32(i, true)) * P1), 23n) * P2 + P3) & MASK;
        i += 4;
    }
    for (; i < bytes.length; i++) h = (rotl64(h ^ (BigInt(bytes[i]) * P5), 11n) * P1) & MASK;
    h = ((h ^ (h >> 33n)) * P2) & MASK;
    h = ((h ^ (h >> 29n)) * P3) & MASK;
    return h ^ (h >> 32n);
}

function rotl32(n: number, bits: number): number {
    return (n << bits) | (n >>> (32 - bits));
}

function xxHash32(input: unknown, seed: unknown = 0): number {
    const bytes = bytesOf(input), s = Number(seed64(seed) & 0xffffffffn);
    const data = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const p1 = 0x9e3779b1, p2 = 0x85ebca77, p3 = 0xc2b2ae3d, p4 = 0x27d4eb2f, p5 = 0x165667b1;
    let h = s + p5, i = 0;
    if (bytes.length >= 16) {
        const lanes = [s + p1 + p2, s + p2, s, s - p1];
        do {
            for (let lane = 0; lane < 4; lane++, i += 4) lanes[lane] = Math.imul(rotl32(lanes[lane] + Math.imul(data.getUint32(i, true), p2), 13), p1);
        } while (i + 16 <= bytes.length);
        h = rotl32(lanes[0], 1) + rotl32(lanes[1], 7) + rotl32(lanes[2], 12) + rotl32(lanes[3], 18);
    }
    h += bytes.length;
    for (; i + 4 <= bytes.length; i += 4) h = Math.imul(rotl32(h + Math.imul(data.getUint32(i, true), p3), 17), p4);
    for (; i < bytes.length; i++) h = Math.imul(rotl32(h + Math.imul(bytes[i], p5), 11), p1);
    h = Math.imul(h ^ (h >>> 15), p2);
    h = Math.imul(h ^ (h >>> 13), p3);
    return (h ^ (h >>> 16)) >>> 0;
}

/** Content hashes used for cache keys and file checksums. The default is seeded wyhash. */
export const hash = ObjectAssign(function hash(input: unknown, seed: unknown = 0): bigint {
    return wyhash(input, seed);
}, {
    wyhash, xxHash32, xxHash64,
    crc32(input: unknown, seed: unknown = 0): number {
        return binascii.crc32(bytesOf(input), Number(seed64(seed) & 0xffffffffn));
    },
});
