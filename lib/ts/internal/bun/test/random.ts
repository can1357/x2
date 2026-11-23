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
