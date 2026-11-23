// internal:bun/test/random — the randomness behind `bun test --randomize`, bit-compatible with
// Bun so `--seed=N` gives Bun's order: Zig's `DefaultPrng` (xoshiro256++ seeded through
// SplitMix64), `std.Random.uintLessThan` (Lemire's debiased multiply), Bun's per-file seed
// (wyhash of the file's base name plus the seed; src/wyhash `Wyhash::hash(0, bytes)`), and the
// forward Fisher-Yates of Order.rs `shuffle_with_index`.

const MASK = 0xffffffffffffffffn;

function rotl(value: bigint, k: bigint): bigint {
    return ((value << k) | (value >> (64n - k))) & MASK;
}

/** Zig's `std.Random.DefaultPrng` (`Xoshiro256`, the `++` scrambler). */
export class Prng {
    private readonly s: bigint[];

    constructor(seed: bigint) {
        let x = seed & MASK;
        const splitmix = () => {
            x = (x + 0x9e3779b97f4a7c15n) & MASK;
            let z = x;
            z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & MASK;
            z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & MASK;
            return z ^ (z >> 31n);
        };
        this.s = [splitmix(), splitmix(), splitmix(), splitmix()];
    }

    nextU64(): bigint {
        const s = this.s;
        const result = (rotl((s[0] + s[3]) & MASK, 23n) + s[0]) & MASK;
        const t = (s[1] << 17n) & MASK;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = rotl(s[3], 45n);
        return result;
    }

    /** `std.Random.uintLessThan(u64, lessThan)`. */
    uintLessThan(lessThan: bigint): bigint {
        let x = this.nextU64();
        let m = x * lessThan;
        let l = m & MASK;
        if (l < lessThan) {
            let t = (-lessThan) & MASK;
            if (t >= lessThan) {
                t -= lessThan;
                if (t >= lessThan) t %= lessThan;
            }
            while (l < t) {
                x = this.nextU64();
                m = x * lessThan;
                l = m & MASK;
            }
        }
        return m >> 64n;
    }
}

/** Order.rs `shuffle_with_index`: forward Fisher-Yates over `items`, in place. */
export function shuffleWithIndex<T>(prng: Prng, items: T[]): void {
    const max = items.length;
    if (max < 2) return;
    for (let i = 0; i < max - 1; i++) {
        const j = i + Number(prng.uintLessThan(BigInt(max - i)));
        [items[i], items[j]] = [items[j], items[i]];
    }
}

const SECRET = [0xa0761d6478bd642fn, 0xe7037ed1a0b428dbn, 0x8ebc6af09c88c6e3n, 0x589965cc75374cc3n];

function mum(a: bigint, b: bigint): [bigint, bigint] {
    const x = a * b;
    return [x & MASK, x >> 64n];
}

function mix(a: bigint, b: bigint): bigint {
    const [lo, hi] = mum(a, b);
    return lo ^ hi;
}

function read(bytes: Uint8Array, offset: number, width: number): bigint {
    let value = 0n;
    for (let i = width - 1; i >= 0; i--) value = (value << 8n) | BigInt(bytes[offset + i]);
    return value;
}

/** Bun's `wyhash::hash(bytes)` (`Wyhash::hash(0, bytes)`, Zig's final wyhash). */
export function wyhash(bytes: Uint8Array): bigint {
    const seed = 0n;
    const s0 = seed ^ mix(seed ^ SECRET[0], SECRET[1]);
    const state = [s0, s0, s0];
    let a: bigint;
    let b: bigint;
    const length = bytes.length;
    if (length <= 16) {
        if (length >= 4) {
            const end = length - 4;
            const quarter = (length >> 3) << 2;
            a = (read(bytes, 0, 4) << 32n) | read(bytes, quarter, 4);
            b = (read(bytes, end, 4) << 32n) | read(bytes, end - quarter, 4);
        } else if (length > 0) {
            a = (BigInt(bytes[0]) << 16n) | (BigInt(bytes[length >> 1]) << 8n) | BigInt(bytes[length - 1]);
            b = 0n;
        } else {
            a = 0n;
            b = 0n;
        }
    } else {
        let i = 0;
        if (length >= 48) {
            while (i < length - 48) {
                state[0] = mix(read(bytes, i, 8) ^ SECRET[1], read(bytes, i + 8, 8) ^ state[0]);
                state[1] = mix(read(bytes, i + 16, 8) ^ SECRET[2], read(bytes, i + 24, 8) ^ state[1]);
                state[2] = mix(read(bytes, i + 32, 8) ^ SECRET[3], read(bytes, i + 40, 8) ^ state[2]);
                i += 48;
            }
            state[0] ^= state[1] ^ state[2];
        }
        // `final1(input, i)`: 16-byte rounds over the rest, then the last 16 bytes.
        let j = i;
        while (j + 16 < length) {
            state[0] = mix(read(bytes, j, 8) ^ SECRET[1], read(bytes, j + 8, 8) ^ state[0]);
            j += 16;
        }
        a = read(bytes, length - 16, 8);
        b = read(bytes, length - 8, 8);
    }
    a ^= SECRET[1];
    b ^= state[0];
    [a, b] = mum(a, b);
    return mix(a ^ SECRET[0] ^ BigInt(length), b ^ SECRET[1]);
}
