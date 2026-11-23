// internal:bun/test/diff — the Jest-style diff `bun:test` matchers print: hunks of expected (`-`)
// against received (`+`) lines with changed characters highlighted, long runs of unchanged lines
// elided behind `@@ -a,b +c,d @@` headers, over-long lines truncated in the middle.
//
// Ported from Bun src/runtime/test_runner/diff/printDiff.rs, src/runtime/test_runner/diff_format.rs
// and the line/character differ it uses, src/text_diff/lib.rs (Myers' O(ND) algorithm in its
// linear-space bidirectional form with work bounds, unique-line anchoring, and
// diff-match-patch's merge and semantic cleanups).
//
// Like Bun, the differ works on the UTF-8 bytes of the texts: hunk offsets, the elision of long
// lines and their "N bytes truncated" count are in bytes.

import { prettyFormat } from "internal:bun/test/format";
import { state } from "internal:bun/test/state";

// ───────────────────────────── UTF-8 ─────────────────────────────

/** UTF-8 bytes of `text`; lone surrogates become U+FFFD as Bun's UTF-16 → UTF-8 conversion writes. */
function utf8Encode(text: string): Uint8Array {
    const out: number[] = [];
    for (let i = 0; i < text.length; i++) {
        let c = text.charCodeAt(i);
        if (c >= 0xd800 && c <= 0xdbff && i + 1 < text.length) {
            const d = text.charCodeAt(i + 1);
            if (d >= 0xdc00 && d <= 0xdfff) {
                c = 0x10000 + ((c - 0xd800) << 10) + (d - 0xdc00);
                i += 1;
            } else {
                c = 0xfffd;
            }
        } else if (c >= 0xd800 && c <= 0xdfff) {
            c = 0xfffd;
        }
        if (c < 0x80) {
            out.push(c);
        } else if (c < 0x800) {
            out.push(0xc0 | (c >> 6), 0x80 | (c & 0x3f));
        } else if (c < 0x10000) {
            out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
        } else {
            out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 0x3f), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
        }
    }
    return Uint8Array.from(out);
}

/** Text of UTF-8 `bytes[lo..hi]`; a malformed sequence decodes to U+FFFD per byte. */
function utf8Decode(bytes: Uint8Array, lo: number, hi: number): string {
    let out = "";
    let i = lo;
    while (i < hi) {
        const b = bytes[i];
        if (b < 0x80) {
            // ASCII runs are the common case.
            let j = i + 1;
            while (j < hi && bytes[j] < 0x80) j += 1;
            out += String.fromCharCode(...bytes.subarray(i, j));
            i = j;
            continue;
        }
        const len = b >= 0xf0 ? 4 : b >= 0xe0 ? 3 : b >= 0xc0 ? 2 : 0;
        let ok = len > 0 && i + len <= hi;
        let code = len === 2 ? b & 0x1f : len === 3 ? b & 0x0f : b & 0x07;
        for (let k = 1; ok && k < len; k++) {
            const cont = bytes[i + k];
            if ((cont & 0xc0) !== 0x80) ok = false;
            else code = (code << 6) | (cont & 0x3f);
        }
        if (!ok) {
            out += "\ufffd";
            i += 1;
            continue;
        }
        out += String.fromCodePoint(code);
        i += len;
    }
    return out;
}

/** Whether `s[i]` exists and is a UTF-8 continuation byte. */
function isUtf8Cont(s: Uint8Array, i: number): boolean {
    return i < s.length && (s[i] & 0xc0) === 0x80;
}

function indexOfByte(text: Uint8Array, byte: number, from: number, to: number): number {
    for (let i = from; i < to; i++) {
        if (text[i] === byte) return i;
    }
    return -1;
}

function lastIndexOfByte(text: Uint8Array, byte: number, from: number, to: number): number {
    for (let i = to - 1; i >= from; i--) {
        if (text[i] === byte) return i;
    }
    return -1;
}

function countByte(text: Uint8Array, byte: number, from: number, to: number): number {
    let n = 0;
    for (let i = from; i < to; i++) {
        if (text[i] === byte) n += 1;
    }
    return n;
}

/** The first place of `needle[nlo..nhi]` in `hay[hlo..hhi]`, relative to `hlo`, or -1. */
function indexOfBytes(hay: Uint8Array, hlo: number, hhi: number, needle: Uint8Array, nlo: number, nhi: number): number {
    const n = nhi - nlo;
    if (n === 0) return 0;
    const first = needle[nlo];
    for (let i = hlo; i + n <= hhi; i++) {
        if (hay[i] !== first) continue;
        let k = 1;
        while (k < n && hay[i + k] === needle[nlo + k]) k += 1;
        if (k === n) return i - hlo;
    }
    return -1;
}

// ───────────────────────────── hunks ─────────────────────────────

/**
 * `a[aLo..aHi]` was replaced by `b[bLo..bHi]`. Either range may be empty but not both. A list of
 * hunks is sorted, non-overlapping, and everything between consecutive hunks is equal.
 */
interface Hunk {
    aLo: number;
    aHi: number;
    bLo: number;
    bHi: number;
}

function deleted(h: Hunk): number {
    return h.aHi - h.aLo;
}

function inserted(h: Hunk): number {
    return h.bHi - h.bLo;
}

/** A sequence the differ works on: bytes (character mode) or line ids (line mode). */
type Seq = Uint8Array | Uint32Array;

function commonPrefix(a: Seq, alo: number, ahi: number, b: Seq, blo: number, bhi: number): number {
    const n = Math.min(ahi - alo, bhi - blo);
    let i = 0;
    while (i < n && a[alo + i] === b[blo + i]) i += 1;
    return i;
}

function commonSuffix(a: Seq, alo: number, ahi: number, b: Seq, blo: number, bhi: number): number {
    const n = Math.min(ahi - alo, bhi - blo);
    let i = 0;
    while (i < n && a[ahi - 1 - i] === b[bhi - 1 - i]) i += 1;
    return i;
}

// ───────────────────────────── Myers core ─────────────────────────────

const NONE = -1073741824;
/** Positions are held as 32-bit integers inside the search. */
const MAX_LEN = Math.floor(2147483647 / 4);
/** Probe depth below a greedy cut never drops under this. */
const MIN_PROBE = 64;
/** Anchors are used only if the in-order unique matches number at least 1/ANCHOR_COVERAGE of the shorter side. */
const ANCHOR_COVERAGE = 4;

/** How hard each box is searched; all limits count Myers steps, so behaviour is deterministic. */
interface Policy {
    probe: number;
    exhaustiveMax: number;
    exhaustivePerElem: number;
    exhaustiveQuota: number;
    work: number;
}

const LINES: Policy = {
    probe: 512,
    exhaustiveMax: 4096,
    exhaustivePerElem: 2048,
    exhaustiveQuota: 60_000_000,
    work: 24_000_000,
};
const LINE_WORK_PER_TOKEN = 32;
const CHARS: Policy = {
    probe: 256,
    exhaustiveMax: 2048,
    exhaustivePerElem: 1024,
    exhaustiveQuota: 40_000_000,
    work: 4_000_000,
};
const CHAR_WORK_PER_BYTE = 2;

/** Integer square root (Rust `usize::isqrt`). */
function isqrt(n: number): number {
    if (n <= 0) return 0;
    let r = Math.floor(Math.sqrt(n));
    while (r * r > n) r -= 1;
    while ((r + 1) * (r + 1) <= n) r += 1;
    return r;
}

function exhaustiveDepth(policy: Policy, n: number): number {
    return Math.min(policy.exhaustiveMax, isqrt(n * policy.exhaustivePerElem), Math.floor(policy.exhaustiveQuota / Math.max(n, 1)));
}

/** Diagonals worth visiting at step `d`: `[-d, d]` clipped to the grid, keeping k ≡ d (mod 2). */
function diagRange(d: number, n: number, m: number): [number, number] {
    let lo = -d;
    if (lo < -m) lo = -m + ((d - m) & 1);
    let hi = d;
    if (hi > n) hi = n - ((d - n) & 1);
    return [lo, hi];
}

/** A sub-box `a[alo..ahi] × b[blo..bhi]` still to be solved. */
interface Job {
    alo: number;
    ahi: number;
    blo: number;
    bhi: number;
    probe: number;
    /** Whether an exhaustive attempt is still allowed in this box; false below a greedy cut. */
    exhaustive: boolean;
}

function job(lo: [number, number], hi: [number, number], probe: number, exhaustive: boolean): Job {
    return { alo: lo[0], blo: lo[1], ahi: hi[0], bhi: hi[1], probe, exhaustive };
}

/** Exact split point, or the greedy forward and reverse points when out of budget. */
type Split = { exact: true; x: number; y: number } | { exact: false; f: [number, number]; r: [number, number] };

class Myers {
    private vf: Int32Array = new Int32Array(0);
    private vb: Int32Array = new Int32Array(0);
    /** Steps left out of `policy.work`. */
    private workLeft: number;
    private anchors:
        | { countA: Uint32Array; countB: Uint32Array; posB: Uint32Array; pairs: [number, number][]; tails: number[]; prev: number[] }
        | undefined;

    constructor(
        private readonly a: Seq,
        private readonly b: Seq,
        private readonly policy: Policy,
        /** Line ids: the unique-token anchor split applies. */
        private readonly anchored: boolean,
    ) {
        this.workLeft = policy.work;
    }

    /** Marks every element of `a[aLo..aHi]` / `b[bLo..bHi]` that is not part of a longest common subsequence as changed. */
    run(aLo: number, aHi: number, bLo: number, bHi: number, changedA: boolean[], changedB: boolean[]): void {
        const { a, b } = this;
        const stack: Job[] = [job([aLo, bLo], [aHi, bHi], this.policy.probe, true)];
        for (;;) {
            const current = stack.pop();
            if (current === undefined) break;
            let { alo, ahi, blo, bhi } = current;
            const { probe, exhaustive } = current;
            const p = commonPrefix(a, alo, ahi, b, blo, bhi);
            alo += p;
            blo += p;
            const s = commonSuffix(a, alo, ahi, b, blo, bhi);
            ahi -= s;
            bhi -= s;

            if (alo === ahi) {
                changedB.fill(true, blo, bhi);
                continue;
            }
            if (blo === bhi) {
                changedA.fill(true, alo, ahi);
                continue;
            }
            if (ahi - alo === 1) {
                const x = a[alo];
                changedB.fill(true, blo, bhi);
                let j = -1;
                for (let t = blo; t < bhi; t++) {
                    if (b[t] === x) {
                        j = t;
                        break;
                    }
                }
                if (j >= 0) changedB[j] = false;
                else changedA[alo] = true;
                continue;
            }
            if (bhi - blo === 1) {
                const y = b[blo];
                changedA.fill(true, alo, ahi);
                let i = -1;
                for (let t = alo; t < ahi; t++) {
                    if (a[t] === y) {
                        i = t;
                        break;
                    }
                }
                if (i >= 0) changedA[i] = false;
                else changedB[blo] = true;
                continue;
            }
            if (this.workLeft <= 0) {
                changedA.fill(true, alo, ahi);
                changedB.fill(true, blo, bhi);
                continue;
            }

            let tried = this.tryExact(alo, ahi, blo, bhi, probe, probe, exhaustive, stack);
            if (tried === undefined) continue;
            let [f, r] = tried;
            // Below a greedy cut neither fallback is retried.
            if (exhaustive) {
                const n = ahi - alo + (bhi - blo);
                const depth = Math.min(exhaustiveDepth(this.policy, n), isqrt(Math.floor(Math.max(this.workLeft, 0) / 2)));
                if (depth > probe) {
                    tried = this.tryExact(alo, ahi, blo, bhi, depth, probe, true, stack);
                    if (tried === undefined) continue;
                    [f, r] = tried;
                }
                if (this.anchored && this.splitAtAnchors(alo, ahi, blo, bhi, stack)) continue;
            }

            const inside = (pt: [number, number]) => !(pt[0] === alo && pt[1] === blo) && !(pt[0] === ahi && pt[1] === bhi);
            // Cut at whichever of the two points lie strictly inside the box.
            const cuts: [number, number][] = [[alo, blo]];
            if (inside(f)) cuts.push(f);
            if (inside(r) && (cuts.length === 1 || (f[0] <= r[0] && f[1] <= r[1] && !(f[0] === r[0] && f[1] === r[1])))) {
                cuts.push(r);
            }
            if (cuts.length === 1) {
                changedA.fill(true, alo, ahi);
                changedB.fill(true, blo, bhi);
                continue;
            }
            const n = cuts.length;
            cuts.push([ahi, bhi]);
            const nextProbe = Math.max(Math.floor(probe / 2), MIN_PROBE);
            for (let c = 0; c < n; c++) stack.push(job(cuts[c], cuts[c + 1], nextProbe, false));
        }
    }

    /** Runs `middle` at `depth`; on success queues the two halves and returns undefined, else the greedy cut points. */
    private tryExact(
        alo: number,
        ahi: number,
        blo: number,
        bhi: number,
        depth: number,
        probe: number,
        exhaustive: boolean,
        stack: Job[],
    ): [[number, number], [number, number]] | undefined {
        const split = this.middle(alo, ahi, blo, bhi, depth);
        if (split.exact) {
            const { x, y } = split;
            if (!(x === alo && y === blo) && !(x === ahi && y === bhi)) {
                stack.push(job([alo, blo], [x, y], probe, exhaustive));
                stack.push(job([x, y], [ahi, bhi], probe, exhaustive));
                return undefined;
            }
            return [
                [alo, blo],
                [alo, blo],
            ];
        }
        return [split.f, split.r];
    }

    /**
     * Patience-style split: tokens that occur exactly once on each side of the box, taken in their
     * longest jointly-increasing run, are fixed as matches and the box is cut at each — if that run
     * covers a good part of the box. Returns false if not applied.
     */
    private splitAtAnchors(alo: number, ahi: number, blo: number, bhi: number, stack: Job[]): boolean {
        const probe = this.policy.probe;
        this.workLeft -= ahi - alo + (bhi - blo);
        const { a, b } = this;
        if (this.anchors === undefined) {
            let max = 0;
            for (let i = 0; i < a.length; i++) max = Math.max(max, a[i]);
            for (let i = 0; i < b.length; i++) max = Math.max(max, b[i]);
            const ids = max + 1;
            this.anchors = {
                countA: new Uint32Array(ids),
                countB: new Uint32Array(ids),
                posB: new Uint32Array(ids),
                pairs: [],
                tails: [],
                prev: [],
            };
        }
        const an = this.anchors;
        for (let i = alo; i < ahi; i++) an.countA[a[i]] += 1;
        for (let j = blo; j < bhi; j++) {
            an.countB[b[j]] += 1;
            an.posB[b[j]] = j;
        }
        an.pairs = [];
        for (let i = alo; i < ahi; i++) {
            const id = a[i];
            if (an.countA[id] === 1 && an.countB[id] === 1) an.pairs.push([i, an.posB[id]]);
        }
        for (let i = alo; i < ahi; i++) an.countA[a[i]] = 0;
        for (let j = blo; j < bhi; j++) an.countB[b[j]] = 0;
        const needed = Math.max(Math.floor(Math.min(ahi - alo, bhi - blo) / ANCHOR_COVERAGE), 1);
        if (an.pairs.length < needed) return false;

        // Longest increasing subsequence of `pairs` by b-position (a is already increasing).
        const tails: number[] = [];
        const prev: number[] = new Array(an.pairs.length).fill(-1);
        for (let idx = 0; idx < an.pairs.length; idx++) {
            const j = an.pairs[idx][1];
            let lo = 0;
            let hi = tails.length;
            while (lo < hi) {
                const mid = (lo + hi) >>> 1;
                if (an.pairs[tails[mid]][1] < j) lo = mid + 1;
                else hi = mid;
            }
            if (lo > 0) prev[idx] = tails[lo - 1];
            if (lo === tails.length) tails.push(idx);
            else tails[lo] = idx;
        }
        if (tails.length < needed) return false;
        const run: number[] = [];
        let cur = tails[tails.length - 1];
        while (cur !== -1) {
            run.push(cur);
            cur = prev[cur];
        }

        let ea = ahi;
        let eb = bhi;
        const push = (lo1: number, hi1: number, lo2: number, hi2: number) => {
            if (lo1 < hi1 || lo2 < hi2) stack.push(job([lo1, lo2], [hi1, hi2], probe, true));
        };
        for (const pi of run) {
            const [i, j] = an.pairs[pi];
            push(i + 1, ea, j + 1, eb);
            ea = i;
            eb = j;
        }
        push(alo, ea, blo, eb);
        return true;
    }

    /**
     * Bidirectional search for a point on an optimal edit path through the box, giving up after
     * `depth` steps from each end. The box has no common prefix or suffix and both sides are non-empty.
     */
    private middle(alo: number, ahi: number, blo: number, bhi: number, depth: number): Split {
        const { a, b } = this;
        const n = ahi - alo;
        const m = bhi - blo;
        const delta = n - m;
        const dmax = Math.floor((n + m + 1) / 2);
        const bmax = Math.min(dmax, depth);
        const off = bmax + 1;
        const size = 2 * bmax + 3;
        if (this.vf.length < size) {
            this.vf = new Int32Array(size);
            this.vb = new Int32Array(size);
        }
        const vf = this.vf;
        const vb = this.vb;
        vf.fill(NONE, 0, size);
        vb.fill(NONE, 0, size);
        vf[off + 1] = 0;
        vb[off + 1] = 0;
        // If the total length is odd the fronts can only meet during the forward phase.
        const front = (delta & 1) !== 0;

        // Forward walk over `a`/`b`; reverse walk over the mirrored sequences, where
        // x counts elements consumed from the end.
        const walk = (d: number, reverse: boolean, check: boolean, cd: number): Split | undefined => {
            const v = reverse ? vb : vf;
            const other = reverse ? vf : vb;
            let [k, kmax] = diagRange(d, n, m);
            const clo = delta - cd;
            const chi = delta + cd;
            let lim = n < m + k ? n : m + k;
            let i = k + off;
            let lo = v[i - 1];
            while (k <= kmax) {
                const hi = v[i + 1];
                let x = lo + 1 > hi ? lo + 1 : hi;
                if (x > lim) {
                    x = lo + 1 < hi ? lo + 1 : hi;
                    if (x < 0 || x > lim) x = v[i];
                }
                if (x >= 0) {
                    const y = x - k;
                    if (reverse) {
                        if (x < n && y < m && a[ahi - 1 - x] === b[bhi - 1 - y]) {
                            let t = 0;
                            const limit = Math.min(n - x - 1, m - y - 1);
                            while (t < limit && a[ahi - 2 - x - t] === b[bhi - 2 - y - t]) t += 1;
                            x += 1 + t;
                        }
                    } else if (x < n && y < m && a[alo + x] === b[blo + y]) {
                        let t = 0;
                        const limit = Math.min(n - x - 1, m - y - 1);
                        while (t < limit && a[alo + x + 1 + t] === b[blo + y + 1 + t]) t += 1;
                        x += 1 + t;
                    }
                    v[i] = x;
                    if (check && k >= clo && k <= chi) {
                        const x2 = other[delta - k + off];
                        if (x2 >= 0 && x + x2 >= n) {
                            if (!reverse) {
                                this.workLeft -= (d + 1) * (d + 1);
                                return { exact: true, x: alo + x, y: blo + (x - k) };
                            }
                            const kf = delta - k;
                            const xf = vf[kf + off];
                            this.workLeft -= (d + 1) * (d + 2);
                            return { exact: true, x: alo + xf, y: blo + (xf - kf) };
                        }
                    }
                }
                lo = hi;
                k += 2;
                i += 2;
                lim = lim + 2 < n ? lim + 2 : n;
            }
            return undefined;
        };

        for (let d = 0; d <= bmax; d++) {
            const forward = walk(d, false, front, d - 1);
            if (forward !== undefined) return forward;
            const backward = walk(d, true, !front, d);
            if (backward !== undefined) return backward;
        }

        this.workLeft -= (bmax + 1) * (bmax + 2);
        // Each diagonal still holds its furthest point; pick the one with the most progress.
        const best = (v: Int32Array): [number, number] => {
            let score = -1;
            let bx = 0;
            let by = 0;
            for (let k = -bmax; k <= bmax; k++) {
                const x = v[k + off];
                if (x >= 0 && x - k <= m && 2 * x - k > score) {
                    score = 2 * x - k;
                    bx = x;
                    by = x - k;
                }
            }
            return [bx, by];
        };
        const [fx, fy] = best(vf);
        const [rx, ry] = best(vb);
        return { exact: false, f: [alo + fx, blo + fy], r: [alo + (n - rx), blo + (m - ry)] };
    }
}

/** Collects maximal runs of changed elements into hunks. */
function hunksFromChanged(a: Seq, b: Seq, changedA: boolean[], changedB: boolean[], out: Hunk[]): void {
    const n = changedA.length;
    const m = changedB.length;
    let i = 0;
    let j = 0;
    while (i < n || j < m) {
        if (i < n && j < m && !changedA[i] && !changedB[j]) {
            i += 1;
            j += 1;
            continue;
        }
        const aLo = i;
        const bLo = j;
        while (i < n && changedA[i]) i += 1;
        while (j < m && changedB[j]) j += 1;
        pushTrimmed(a, b, { aLo, aHi: i, bLo, bHi: j }, out);
    }
}

function pushTrimmed(a: Seq, b: Seq, h: Hunk, out: Hunk[]): void {
    const p = commonPrefix(a, h.aLo, h.aHi, b, h.bLo, h.bHi);
    h.aLo += p;
    h.bLo += p;
    const s = commonSuffix(a, h.aLo, h.aHi, b, h.bLo, h.bHi);
    h.aHi -= s;
    h.bHi -= s;
    if (h.aLo < h.aHi || h.bLo < h.bHi) out.push(h);
}

function pushNonempty(hunks: Hunk[], h: Hunk): void {
    if (h.aLo < h.aHi || h.bLo < h.bHi) hunks.push(h);
}

// ───────────────────────────── line mode ─────────────────────────────

/**
 * Splits `text[lo..hi]` into lines (each keeping its `\n`; the last may lack one), interning each.
 * Appends token ids and `lines + 1` byte offsets.
 */
function tokenize(text: Uint8Array, lo: number, hi: number, interner: Map<string, number>, ids: number[], offs: number[]): void {
    const first = offs.length;
    offs.push(lo);
    let at = lo;
    for (;;) {
        const i = indexOfByte(text, 0x0a, at, hi);
        if (i < 0) break;
        at = i + 1;
        offs.push(at);
    }
    if (offs[offs.length - 1] !== hi) offs.push(hi);
    let start = lo;
    for (let k = first + 1; k < offs.length; k++) {
        const end = offs[k];
        let key = "";
        for (let t = start; t < end; t++) key += String.fromCharCode(text[t]);
        let id = interner.get(key);
        if (id === undefined) {
            id = interner.size;
            interner.set(key, id);
        }
        ids.push(id);
        start = end;
    }
}

/** Line-level diff. Returned hunks are byte offsets into `a` and `b`, on line boundaries. */
function diffLines(a: Uint8Array, b: Uint8Array): Hunk[] {
    const p = commonPrefix(a, 0, a.length, b, 0, b.length);
    if (p === a.length && p === b.length) return [];
    if (Math.max(a.length, b.length) >= MAX_LEN) return [{ aLo: 0, aHi: a.length, bLo: 0, bHi: b.length }];
    const head = p > 0 && a[p - 1] === 0x0a ? p : lastIndexOfByte(a, 0x0a, 0, p) + 1;
    const s = commonSuffix(a, head, a.length, b, head, b.length);
    let aEnd = a.length - s;
    let bEnd = b.length - s;
    const aAtLineStart = aEnd === head || a[aEnd - 1] === 0x0a;
    const bAtLineStart = bEnd === head || b[bEnd - 1] === 0x0a;
    if (!(aAtLineStart && bAtLineStart)) {
        const i = indexOfByte(a, 0x0a, aEnd, a.length);
        if (i >= 0) {
            const step = i - aEnd + 1;
            aEnd += step;
            bEnd += step;
        } else {
            aEnd = a.length;
            bEnd = b.length;
        }
    }

    // One side's middle empty, or a single line: no search needed.
    if (aEnd === head || bEnd === head) {
        const hunks = [{ aLo: head, aHi: aEnd, bLo: head, bHi: bEnd }];
        slideLineHunks(hunks, a, b);
        return hunks;
    }
    const single = (text: Uint8Array, hi: number) => {
        const i = indexOfByte(text, 0x0a, head, hi);
        return i < 0 || i + 1 === hi;
    };
    if (single(a, aEnd) || single(b, bEnd)) {
        const hunks = single(a, aEnd) ? oneVsLines(a, aEnd, b, bEnd, head, false) : oneVsLines(b, bEnd, a, aEnd, head, true);
        slideLineHunks(hunks, a, b);
        return hunks;
    }

    const interner = new Map<string, number>();
    const ta: number[] = [];
    const tb: number[] = [];
    const offsA: number[] = [];
    const offsB: number[] = [];
    tokenize(a, head, aEnd, interner, ta, offsA);
    tokenize(b, head, bEnd, interner, tb, offsB);
    const na = ta.length;
    const nb = tb.length;

    // A line that never occurs on the other side cannot be part of any common subsequence: it is
    // marked changed up front and left out of the sequences handed to Myers.
    const occA = new Uint32Array(interner.size);
    const occB = new Uint32Array(interner.size);
    for (const t of ta) occA[t] += 1;
    for (const t of tb) occB[t] += 1;
    const changedA: boolean[] = new Array(na).fill(false);
    const changedB: boolean[] = new Array(nb).fill(false);
    const ra: number[] = [];
    const mapA: number[] = [];
    for (let i = 0; i < na; i++) {
        if (occB[ta[i]] === 0) changedA[i] = true;
        else {
            ra.push(ta[i]);
            mapA.push(i);
        }
    }
    const rb: number[] = [];
    const mapB: number[] = [];
    for (let j = 0; j < nb; j++) {
        if (occA[tb[j]] === 0) changedB[j] = true;
        else {
            rb.push(tb[j]);
            mapB.push(j);
        }
    }

    if (ra.length > 0 && rb.length > 0) {
        const n = ra.length + rb.length;
        const rchangedA: boolean[] = new Array(ra.length).fill(false);
        const rchangedB: boolean[] = new Array(rb.length).fill(false);
        const policy = { ...LINES, work: LINES.work + n * LINE_WORK_PER_TOKEN };
        new Myers(Uint32Array.from(ra), Uint32Array.from(rb), policy, true).run(0, ra.length, 0, rb.length, rchangedA, rchangedB);
        for (let ri = 0; ri < rchangedA.length; ri++) {
            if (rchangedA[ri]) changedA[mapA[ri]] = true;
        }
        for (let rj = 0; rj < rchangedB.length; rj++) {
            if (rchangedB[rj]) changedB[mapB[rj]] = true;
        }
    } else {
        changedA.fill(true);
        changedB.fill(true);
    }

    const hunks: Hunk[] = [];
    hunksFromChanged(Uint32Array.from(ta), Uint32Array.from(tb), changedA, changedB, hunks);
    for (const h of hunks) {
        h.aLo = offsA[h.aLo];
        h.aHi = offsA[h.aHi];
        h.bLo = offsB[h.bLo];
        h.bHi = offsB[h.bHi];
    }
    slideLineHunks(hunks, a, b);
    return hunks;
}

/** `cleanup_merge`'s slide pass applied to line-boundary byte hunks, repeated until stable. */
function slideLineHunks(hunks: Hunk[], a: Uint8Array, b: Uint8Array): void {
    while (slideSingleEdits(hunks, a, b, true)) {
        let w = 1;
        for (let r = 1; r < hunks.length; r++) {
            const h = hunks[r];
            if (hunks[w - 1].aHi === h.aLo && hunks[w - 1].bHi === h.bLo) {
                hunks[w - 1].aHi = h.aHi;
                hunks[w - 1].bHi = h.bHi;
            } else {
                hunks[w] = h;
                w += 1;
            }
        }
        hunks.length = w;
    }
}

function seqEqual(x: Seq, xlo: number, y: Seq, ylo: number, len: number): boolean {
    for (let i = 0; i < len; i++) {
        if (x[xlo + i] !== y[ylo + i]) return false;
    }
    return true;
}

/**
 * diff-match-patch `diff_cleanupMerge`, second half: a pure insertion or deletion that ends with
 * the entire equality before it (or starts with the entire equality after it) is slid over that
 * equality. With `wholeLines`, only slides that keep the hunk on line boundaries are taken.
 */
function slideSingleEdits(hunks: Hunk[], a: Seq, b: Seq, wholeLines: boolean): boolean {
    let changed = false;
    for (let i = 0; i < hunks.length; i++) {
        const h = hunks[i];
        if (deleted(h) > 0 && inserted(h) > 0) continue;
        const prevA = i === 0 ? 0 : hunks[i - 1].aHi;
        const nextA = i + 1 === hunks.length ? a.length : hunks[i + 1].aLo;
        const before = h.aLo - prevA;
        const after = nextA - h.aHi;
        if (before === 0 || after === 0) continue;
        const [seq, lo, hi] = deleted(h) > 0 ? [a, h.aLo, h.aHi] : [b, h.bLo, h.bHi];
        const len = hi - lo;
        const boundary = (at: number) => !wholeLines || at === lo || at === hi || seq[at - 1] === 0x0a;
        let by: number;
        if (len >= before && seqEqual(seq, hi - before, seq, lo - before, before) && boundary(hi - before)) {
            by = -before;
        } else if (len >= after && seqEqual(seq, lo, seq, hi, after) && boundary(lo + after)) {
            by = after;
        } else {
            continue;
        }
        hunks[i] = { aLo: h.aLo + by, aHi: h.aHi + by, bLo: h.bLo + by, bHi: h.bHi + by };
        changed = true;
    }
    return changed;
}

/**
 * Hunks for a one-line middle `one[base..oneEnd]` against a multi-line middle `many[base..manyEnd]`.
 * `swapped` means `one` is from b.
 */
function oneVsLines(one: Uint8Array, oneEnd: number, many: Uint8Array, manyEnd: number, base: number, swapped: boolean): Hunk[] {
    const mk = (oLo: number, oHi: number, mLo: number, mHi: number): Hunk =>
        swapped
            ? { aLo: base + mLo, aHi: base + mHi, bLo: base + oLo, bHi: base + oHi }
            : { aLo: base + oLo, aHi: base + oHi, bLo: base + mLo, bHi: base + mHi };
    const oneLen = oneEnd - base;
    const manyLen = manyEnd - base;
    let start = 0;
    while (start < manyLen) {
        const i = indexOfByte(many, 0x0a, base + start, manyEnd);
        const end = i < 0 ? manyLen : i - base + 1;
        if (end - start === oneLen && seqEqual(many, base + start, one, base, oneLen)) {
            const hunks: Hunk[] = [];
            if (start > 0) hunks.push(mk(0, 0, 0, start));
            if (end < manyLen) hunks.push(mk(oneLen, oneLen, end, manyLen));
            return hunks;
        }
        start = end;
    }
    return [mk(0, oneLen, 0, manyLen)];
}

// ───────────────────────────── character mode ─────────────────────────────

/**
 * Character-level diff with diff-match-patch's semantic cleanup applied, for highlighting within a
 * modified line or block. Hunks are byte offsets on UTF-8 sequence boundaries.
 */
function diffChars(a: Uint8Array, b: Uint8Array): Hunk[] {
    const hunks: Hunk[] = [];
    whole(a, b, hunks);
    cleanupMerge(hunks, a, b);
    // Semantic cleanup reasons about edit lengths, so it should see whole characters; it can
    // itself split a sequence again, hence the second pass.
    alignToCharacters(hunks, a);
    cleanupSemantic(hunks, a, b);
    alignToCharacters(hunks, a);
    return hunks;
}

/** Raw hunks for `a` vs `b`, before cleanup. */
function whole(a: Uint8Array, b: Uint8Array, hunks: Hunk[]): void {
    const p = commonPrefix(a, 0, a.length, b, 0, b.length);
    if (p === a.length && p === b.length) return;
    const s = commonSuffix(a, p, a.length, b, p, b.length);
    const maLen = a.length - s - p;
    const mbLen = b.length - s - p;
    const start = hunks.length;
    if (maLen === 0 || mbLen === 0) {
        hunks.push({ aLo: 0, aHi: maLen, bLo: 0, bHi: mbLen });
    } else {
        // The shorter side may appear verbatim inside the longer one.
        const longIsA = maLen >= mbLen;
        const at = longIsA ? indexOfBytes(a, p, p + maLen, b, p, p + mbLen) : indexOfBytes(b, p, p + mbLen, a, p, p + maLen);
        if (at >= 0) {
            const ga = longIsA ? at : 0;
            const gb = longIsA ? 0 : at;
            const common = Math.min(maLen, mbLen);
            pushNonempty(hunks, { aLo: 0, aHi: ga, bLo: 0, bHi: gb });
            pushNonempty(hunks, { aLo: ga + common, aHi: maLen, bLo: gb + common, bHi: mbLen });
        } else if (maLen === 1 || mbLen === 1 || Math.max(a.length, b.length) >= MAX_LEN) {
            hunks.push({ aLo: 0, aHi: maLen, bLo: 0, bHi: mbLen });
        } else {
            const ma = a.subarray(p, p + maLen);
            const mb = b.subarray(p, p + mbLen);
            const changedA: boolean[] = new Array(maLen).fill(false);
            const changedB: boolean[] = new Array(mbLen).fill(false);
            const policy = { ...CHARS, work: CHARS.work + (maLen + mbLen) * CHAR_WORK_PER_BYTE };
            new Myers(ma, mb, policy, false).run(0, maLen, 0, mbLen, changedA, changedB);
            hunksFromChanged(ma, mb, changedA, changedB, hunks);
        }
    }
    for (let i = start; i < hunks.length; i++) {
        const h = hunks[i];
        h.aLo += p;
        h.aHi += p;
        h.bLo += p;
        h.bHi += p;
    }
}

/**
 * diff-match-patch `diff_cleanupMerge`: common prefix/suffix inside a hunk is factored out
 * (joining hunks that come to touch), and single edits are slid over a neighbouring equality
 * they repeat.
 */
function cleanupMerge(hunks: Hunk[], a: Seq, b: Seq): void {
    for (;;) {
        let w = 0;
        for (let r = 0; r < hunks.length; r++) {
            const h = { ...hunks[r] };
            if (h.aLo < h.aHi && h.bLo < h.bHi) {
                const p = commonPrefix(a, h.aLo, h.aHi, b, h.bLo, h.bHi);
                h.aLo += p;
                h.bLo += p;
                const s = commonSuffix(a, h.aLo, h.aHi, b, h.bLo, h.bHi);
                h.aHi -= s;
                h.bHi -= s;
                if (h.aLo === h.aHi && h.bLo === h.bHi) continue;
            }
            if (w > 0 && hunks[w - 1].aHi === h.aLo && hunks[w - 1].bHi === h.bLo) {
                hunks[w - 1].aHi = h.aHi;
                hunks[w - 1].bHi = h.bHi;
            } else {
                hunks[w] = h;
                w += 1;
            }
        }
        hunks.length = w;
        if (!slideSingleEdits(hunks, a, b, false)) return;
    }
}

/** diff-match-patch `diff_cleanupSemantic`, `diff_cleanupSemanticLossless` and overlap extraction. */
function cleanupSemantic(hunks: Hunk[], a: Uint8Array, b: Uint8Array): void {
    // 1. An equality no longer than the edits on either side of it is noise: fold it into one edit.
    let changed = false;
    let w = 0;
    for (let r = 0; r < hunks.length; r++) {
        let cur = hunks[r];
        while (w > 0) {
            const l = hunks[w - 1];
            const gap = cur.aLo - l.aHi;
            if (gap <= Math.max(deleted(l), inserted(l)) && gap <= Math.max(deleted(cur), inserted(cur))) {
                cur = { aLo: l.aLo, aHi: cur.aHi, bLo: l.bLo, bHi: cur.bHi };
                w -= 1;
                changed = true;
            } else {
                break;
            }
        }
        hunks[w] = cur;
        w += 1;
    }
    hunks.length = w;
    if (changed) cleanupMerge(hunks, a, b);

    // 2. Slide single edits sideways to the most semantically pleasing spot.
    cleanupSemanticLossless(hunks, a, b);

    // 3. `<del>abcxxx</del><ins>xxxdef</ins>` → `<del>abc</del>xxx<ins>def</ins>` (and the mirror)
    //    when the overlap is at least half of either edit.
    const out: Hunk[] = [];
    for (const h of hunks) {
        const delLen = h.aHi - h.aLo;
        const insLen = h.bHi - h.bLo;
        if (delLen === 0 || insLen === 0) {
            out.push(h);
            continue;
        }
        const fwd = commonOverlap(a, h.aLo, h.aHi, b, h.bLo, h.bHi);
        const rev = commonOverlap(b, h.bLo, h.bHi, a, h.aLo, h.aHi);
        if (fwd >= rev) {
            if (fwd > 0 && (fwd * 2 >= delLen || fwd * 2 >= insLen)) {
                pushNonempty(out, { aLo: h.aLo, aHi: h.aHi - fwd, bLo: h.bLo, bHi: h.bLo });
                pushNonempty(out, { aLo: h.aHi, aHi: h.aHi, bLo: h.bLo + fwd, bHi: h.bHi });
                continue;
            }
        } else if (rev * 2 >= delLen || rev * 2 >= insLen) {
            pushNonempty(out, { aLo: h.aLo, aHi: h.aLo, bLo: h.bLo, bHi: h.bHi - rev });
            pushNonempty(out, { aLo: h.aLo + rev, aHi: h.aHi, bLo: h.bHi, bHi: h.bHi });
            continue;
        }
        out.push(h);
    }
    hunks.length = 0;
    hunks.push(...out);
}

function cleanupSemanticLossless(hunks: Hunk[], a: Uint8Array, b: Uint8Array): void {
    let w = 0;
    for (let r = 0; r < hunks.length; r++) {
        const h = hunks[r];
        const prevA = w === 0 ? 0 : hunks[w - 1].aHi;
        const nextA = r + 1 === hunks.length ? a.length : hunks[r + 1].aLo;
        const before = h.aLo - prevA;
        const after = nextA - h.aHi;
        if (before === 0 || after === 0 || (deleted(h) > 0 && inserted(h) > 0)) {
            hunks[w] = h;
            w += 1;
            continue;
        }
        // Work in the coordinates of whichever side holds the edit text.
        const seq = deleted(h) > 0 ? a : b;
        let lo = deleted(h) > 0 ? h.aLo : h.bLo;
        let hi = deleted(h) > 0 ? h.aHi : h.bHi;
        const origLo = lo;
        const eq1Start = lo - before;
        const eq2End = hi + after;

        // First, shift the edit as far left as possible (staying on a character boundary).
        let shift = commonSuffix(seq, eq1Start, lo, seq, lo, hi);
        while (shift > 0 && isUtf8Cont(seq, lo - shift)) shift -= 1;
        lo -= shift;
        hi -= shift;

        // Second, step character by character right, looking for the best fit.
        let bestLo = lo;
        let bestScore = semanticScore(seq, eq1Start, lo, lo, hi) + semanticScore(seq, lo, hi, hi, eq2End);
        while (hi < eq2End && seq[lo] === seq[hi]) {
            lo += 1;
            hi += 1;
            if (isUtf8Cont(seq, lo)) continue;
            const score = semanticScore(seq, eq1Start, lo, lo, hi) + semanticScore(seq, lo, hi, hi, eq2End);
            // The >= encourages trailing rather than leading whitespace on edits.
            if (score >= bestScore) {
                bestLo = lo;
                bestScore = score;
            }
        }

        const delta = bestLo - origLo;
        const moved = { aLo: h.aLo + delta, aHi: h.aHi + delta, bLo: h.bLo + delta, bHi: h.bHi + delta };
        if (r + 1 < hunks.length && moved.aHi === hunks[r + 1].aLo && moved.bHi === hunks[r + 1].bLo) {
            // Joined the next hunk: fold into it and let it be processed in turn.
            hunks[r + 1] = { ...hunks[r + 1], aLo: moved.aLo, bLo: moved.bLo };
        } else if (w > 0 && hunks[w - 1].aHi === moved.aLo && hunks[w - 1].bHi === moved.bLo) {
            hunks[w - 1].aHi = moved.aHi;
            hunks[w - 1].bHi = moved.bHi;
        } else {
            hunks[w] = moved;
            w += 1;
        }
    }
    hunks.length = w;
}

function isAsciiAlphanumeric(c: number): boolean {
    return (c >= 0x30 && c <= 0x39) || (c >= 0x41 && c <= 0x5a) || (c >= 0x61 && c <= 0x7a);
}

/** Rust `u8::is_ascii_whitespace`: space, \t, \n, \x0C, \r. */
function isAsciiWhitespace(c: number): boolean {
    return c === 0x20 || c === 0x09 || c === 0x0a || c === 0x0c || c === 0x0d;
}

function startsWith(seq: Uint8Array, lo: number, hi: number, text: string): boolean {
    if (hi - lo < text.length) return false;
    for (let i = 0; i < text.length; i++) {
        if (seq[lo + i] !== text.charCodeAt(i)) return false;
    }
    return true;
}

function endsWith(seq: Uint8Array, lo: number, hi: number, text: string): boolean {
    return hi - lo >= text.length && startsWith(seq, hi - text.length, hi, text);
}

/** Scores how good a boundary between `one` and `two` is; 6 (best) to 0. */
function semanticScore(seq: Uint8Array, oneLo: number, oneHi: number, twoLo: number, twoHi: number): number {
    if (oneLo === oneHi || twoLo === twoHi) return 6;
    const char1 = seq[oneHi - 1];
    const char2 = seq[twoLo];
    const nonAlphanumeric1 = !isAsciiAlphanumeric(char1);
    const nonAlphanumeric2 = !isAsciiAlphanumeric(char2);
    const whitespace1 = nonAlphanumeric1 && isAsciiWhitespace(char1);
    const whitespace2 = nonAlphanumeric2 && isAsciiWhitespace(char2);
    const lineBreak1 = whitespace1 && (char1 < 0x20 || char1 === 0x7f);
    const lineBreak2 = whitespace2 && (char2 < 0x20 || char2 === 0x7f);
    const blankLine1 = lineBreak1 && (endsWith(seq, oneLo, oneHi, "\n\n") || endsWith(seq, oneLo, oneHi, "\n\r\n"));
    const blankLine2 =
        lineBreak2 &&
        (startsWith(seq, twoLo, twoHi, "\n\n") ||
            startsWith(seq, twoLo, twoHi, "\r\n\n") ||
            startsWith(seq, twoLo, twoHi, "\n\r\n") ||
            startsWith(seq, twoLo, twoHi, "\r\n\r\n"));
    if (blankLine1 || blankLine2) return 5;
    if (lineBreak1 || lineBreak2) return 4;
    if (nonAlphanumeric1 && !whitespace1 && whitespace2) return 3;
    if (whitespace1 || whitespace2) return 2;
    if (nonAlphanumeric1 || nonAlphanumeric2) return 1;
    return 0;
}

const OVERLAP_MAX = 64 << 10;

/** Length of the longest suffix of `x[xlo..xhi]` that is a prefix of `y[ylo..yhi]`. */
function commonOverlap(x: Uint8Array, xlo: number, xhi: number, y: Uint8Array, ylo: number, yhi: number): number {
    const n = Math.min(xhi - xlo, yhi - ylo, OVERLAP_MAX);
    if (n === 0) return 0;
    const xs = xhi - n;
    if (seqEqual(x, xs, y, ylo, n)) return n;
    if (n <= 16) {
        for (let k = n - 1; k >= 1; k--) {
            if (seqEqual(x, xs + n - k, y, ylo, k)) return k;
        }
        return 0;
    }
    // KMP failure function of `y`, then run `x` through the automaton.
    const fail = new Uint32Array(n);
    let k = 0;
    for (let i = 1; i < n; i++) {
        while (k > 0 && y[ylo + i] !== y[ylo + k]) k = fail[k - 1];
        if (y[ylo + i] === y[ylo + k]) k += 1;
        fail[i] = k;
    }
    k = 0;
    for (let i = xs; i < xhi; i++) {
        const c = x[i];
        while (k > 0 && c !== y[ylo + k]) k = fail[k - 1];
        if (c === y[ylo + k]) k += 1;
        if (k === n) k = fail[k - 1];
    }
    return k;
}

/**
 * Widens each hunk so that no edge falls inside a UTF-8 sequence. Edges only move outward
 * through the neighbouring equality; hunks whose separating equality is consumed merge.
 */
function alignToCharacters(hunks: Hunk[], a: Uint8Array): void {
    let w = 0;
    let r = 0;
    while (r < hunks.length) {
        const h = { ...hunks[r] };
        r += 1;
        const floor = w === 0 ? 0 : hunks[w - 1].aHi;
        while (h.aLo > floor && isUtf8Cont(a, h.aLo)) {
            h.aLo -= 1;
            h.bLo -= 1;
        }
        for (;;) {
            const ceil = r < hunks.length ? hunks[r].aLo : a.length;
            while (h.aHi < ceil && isUtf8Cont(a, h.aHi)) {
                h.aHi += 1;
                h.bHi += 1;
            }
            if (r < hunks.length && h.aHi === hunks[r].aLo) {
                h.aHi = hunks[r].aHi;
                h.bHi = hunks[r].bHi;
                r += 1;
                continue;
            }
            break;
        }
        hunks[w] = h;
        w += 1;
    }
    hunks.length = w;
}

// ───────────────────────────── printer ─────────────────────────────

const RESET = "\x1b[0m";
const RED = "\x1b[31m";
const GREEN = "\x1b[32m";
const YELLOW = "\x1b[33m";
const DIM = "\x1b[2m";
const INVERT = "\x1b[7m";
const BRIGHT_WHITE = "\x1b[97m";

interface Style {
    prefix: string;
    prefixColor: string;
    textColor: string;
}

const INSERTED: Style = { prefix: "+ ", prefixColor: RED, textColor: RED };
const REMOVED: Style = { prefix: "- ", prefixColor: GREEN, textColor: GREEN };
const INSERTED_WHITESPACE: Style = { ...INSERTED, textColor: RED + INVERT };
const REMOVED_WHITESPACE: Style = { ...REMOVED, textColor: GREEN + INVERT };
const EQUAL: Style = { prefix: "  ", prefixColor: "", textColor: DIM };
const SINGLE_LINE_INSERTED: Style = { ...INSERTED, prefix: "Received: ", prefixColor: "" };
const SINGLE_LINE_REMOVED: Style = { ...REMOVED, prefix: "Expected: ", prefixColor: "" };

/** Bun's `DiffConfig::default(is_agent, colors)`. */
interface DiffConfig {
    minBytesBeforeChunking: number;
    chunkContextLines: number;
    colors: boolean;
    truncateThreshold: number;
    truncateContext: number;
}

function diffConfig(agent: boolean, colors: boolean): DiffConfig {
    return {
        minBytesBeforeChunking: agent ? 0 : 2 * 1024,
        chunkContextLines: agent ? 1 : 5,
        colors,
        truncateThreshold: agent ? 1024 : 2 * 1024,
        truncateContext: agent ? 50 : 100,
    };
}

/** One row-group of the rendered diff; `equal` covers a whole run of unchanged lines. */
type Segment =
    | { kind: "equal" | "removed" | "inserted"; text: Uint8Array; lo: number; hi: number; lines: number }
    | { kind: "modified"; removed: [number, number]; inserted: [number, number]; removedLines: number; insertedLines: number }
    | { kind: "skipped"; lines: number };

function lineCount(text: Uint8Array, lo: number, hi: number): number {
    return countByte(text, 0x0a, lo, hi) + 1;
}

function maxLineLen(text: Uint8Array, lo: number, hi: number): number {
    let max = 0;
    let start = lo;
    for (;;) {
        const i = indexOfByte(text, 0x0a, start, hi);
        const end = i < 0 ? hi : i;
        max = Math.max(max, end - start);
        if (end === hi) return max;
        start = end + 1;
    }
}

class Printer {
    out = "";
    private readonly limit: number;

    constructor(
        private readonly config: DiffConfig,
        private readonly expected: Uint8Array,
        private readonly received: Uint8Array,
    ) {
        this.limit = Math.max(config.truncateThreshold, config.truncateContext * 2);
    }

    private color(c: string): void {
        if (this.config.colors) this.out += c;
    }

    diff(hunks: Hunk[]): void {
        const { expected, received } = this;
        const end = expected.length;
        // Every segment but the last ends in a newline that belongs to the row structure.
        const seg = (text: Uint8Array, lo: number, hi: number, last: boolean): [number, number, number] => {
            const shownHi = !last && hi > lo && text[hi - 1] === 0x0a ? hi - 1 : hi;
            return [lo, shownHi, lineCount(text, lo, shownHi)];
        };
        let segments: Segment[] = [];
        let prevA = 0;
        for (let i = 0; i < hunks.length; i++) {
            const h = hunks[i];
            if (h.aLo > prevA) {
                const [lo, hi, lines] = seg(expected, prevA, h.aLo, false);
                segments.push({ kind: "equal", text: expected, lo, hi, lines });
            }
            const last = i + 1 === hunks.length && h.aHi === end;
            const [rLo, rHi, removedLines] = seg(expected, h.aLo, h.aHi, last);
            const [iLo, iHi, insertedLines] = seg(received, h.bLo, h.bHi, last);
            if (deleted(h) > 0 && inserted(h) > 0) {
                segments.push({ kind: "modified", removed: [rLo, rHi], inserted: [iLo, iHi], removedLines, insertedLines });
            } else if (deleted(h) > 0) {
                segments.push({ kind: "removed", text: expected, lo: rLo, hi: rHi, lines: removedLines });
            } else {
                segments.push({ kind: "inserted", text: received, lo: iLo, hi: iHi, lines: insertedLines });
            }
            prevA = h.aHi;
        }
        if (prevA < end) {
            const [lo, hi, lines] = seg(expected, prevA, end, true);
            segments.push({ kind: "equal", text: expected, lo, hi, lines });
        }

        const chunked = expected.length > this.config.minBytesBeforeChunking || received.length > this.config.minBytesBeforeChunking;
        if (chunked) {
            // Keep `ctx` lines of each equal run next to a change; elide the rest.
            const ctx = this.config.chunkContextLines;
            const out: Segment[] = [];
            const n = segments.length;
            for (let i = 0; i < n; i++) {
                const s = segments[i];
                if (s.kind !== "equal") {
                    out.push(s);
                    continue;
                }
                const keepHead = i > 0 ? ctx : 0;
                const keepTail = i + 1 < n ? ctx : 0;
                if (s.lines <= keepHead + keepTail) {
                    out.push(s);
                    continue;
                }
                if (keepHead > 0) {
                    let at = s.lo;
                    for (let k = 0; k < keepHead; k++) at = indexOfByte(s.text, 0x0a, at, s.hi) + 1;
                    out.push({ kind: "equal", text: s.text, lo: s.lo, hi: at - 1, lines: keepHead });
                }
                out.push({ kind: "skipped", lines: s.lines - keepHead - keepTail });
                if (keepTail > 0) {
                    let at = s.hi;
                    for (let k = 0; k < keepTail; k++) at = lastIndexOfByte(s.text, 0x0a, s.lo, at);
                    out.push({ kind: "equal", text: s.text, lo: at + 1, hi: s.hi, lines: keepTail });
                }
            }
            segments = out;
        }
        this.segments(segments);
    }

    private segments(segments: Segment[]): void {
        let removedLineNumber = 1;
        let insertedLineNumber = 1;
        let removedDiffLines = 0;
        let insertedDiffLines = 0;
        let wasSkipped = segments.some((s) => s.kind === "skipped");
        for (let i = 0; i < segments.length; i++) {
            const s = segments[i];
            if (s.kind === "skipped") {
                wasSkipped = true;
                removedLineNumber += s.lines;
                insertedLineNumber += s.lines;
                continue;
            }
            if (wasSkipped) {
                wasSkipped = false;
                let original = 0;
                let changed = 0;
                for (let j = i; j < segments.length; j++) {
                    const t = segments[j];
                    if (t.kind === "skipped") break;
                    if (t.kind === "equal") {
                        original += t.lines;
                        changed += t.lines;
                    } else if (t.kind === "removed") {
                        original += t.lines;
                    } else if (t.kind === "inserted") {
                        changed += t.lines;
                    } else if (t.kind === "modified") {
                        original += t.removedLines;
                        changed += t.insertedLines;
                    }
                }
                this.hunkHeader(removedLineNumber, original, insertedLineNumber, changed);
            }
            if (s.kind === "equal") {
                this.rows(s.text, s.lo, s.hi, EQUAL);
                removedLineNumber += s.lines;
                insertedLineNumber += s.lines;
            } else if (s.kind === "removed") {
                this.rows(s.text, s.lo, s.hi, REMOVED);
                removedLineNumber += s.lines;
                removedDiffLines += s.lines;
            } else if (s.kind === "inserted") {
                this.rows(s.text, s.lo, s.hi, INSERTED);
                insertedLineNumber += s.lines;
                insertedDiffLines += s.lines;
            } else if (s.kind === "modified") {
                this.modified(s.removed[0], s.removed[1], s.inserted[0], s.inserted[1], false);
                removedLineNumber += s.removedLines;
                insertedLineNumber += s.insertedLines;
                removedDiffLines += s.removedLines;
                insertedDiffLines += s.insertedLines;
            }
        }
        this.out += "\n";

        // Footer.
        this.color(REMOVED.prefixColor);
        this.out += `- Expected  - ${removedDiffLines}`;
        this.color(RESET);
        this.out += "\n";
        this.color(INSERTED.prefixColor);
        this.out += `+ Received  + ${insertedDiffLines}`;
        this.color(RESET);
    }

    private hunkHeader(originalLine: number, originalCount: number, changedLine: number, changedCount: number): void {
        this.color(YELLOW);
        this.out += `@@ -${originalLine},${originalCount} +${changedLine},${changedCount} @@`;
        this.color(RESET);
        this.out += "\n";
    }

    private prefix(style: Style): void {
        this.color(style.prefixColor);
        this.out += style.prefix;
        this.color(RESET);
    }

    /** `text` as whole rows: prefix, content, newline for each line. */
    private rows(text: Uint8Array, lo: number, hi: number, style: Style): void {
        this.prefix(style);
        this.segment(text, lo, hi, style);
        this.out += "\n";
    }

    /** `text` continuing the current row; embedded newlines start new rows with `style`'s prefix. */
    private segment(text: Uint8Array, lo: number, hi: number, style: Style): void {
        this.color(style.textColor);
        let start = lo;
        for (;;) {
            const i = indexOfByte(text, 0x0a, start, hi);
            const end = i < 0 ? hi : i;
            if (end - start <= this.limit) this.out += utf8Decode(text, start, end);
            else this.truncatedLine(text, start, end, style);
            if (end === hi) break;
            this.color(RESET);
            this.out += "\n";
            this.prefix(style);
            this.color(style.textColor);
            start = end + 1;
        }
        this.color(RESET);
    }

    /** An over-long line with its middle elided. */
    private truncatedLine(text: Uint8Array, lo: number, hi: number, style: Style): void {
        const line = text.subarray(lo, hi);
        let head = this.config.truncateContext;
        let tail = line.length - this.config.truncateContext;
        while (head > 0 && isUtf8Cont(line, head)) head -= 1;
        while (isUtf8Cont(line, tail)) tail += 1;
        this.out += utf8Decode(line, 0, head);
        this.color(RESET);
        this.color(BRIGHT_WHITE);
        this.out += `... (${tail - head} bytes truncated) ...`;
        this.color(RESET);
        this.color(style.textColor);
        this.out += utf8Decode(line, tail, line.length);
    }

    private modifiedWithoutHighlight(rLo: number, rHi: number, iLo: number, iHi: number, rs: Style, is: Style, singleLine: boolean): void {
        this.prefix(rs);
        this.segment(this.expected, rLo, rHi, REMOVED);
        this.out += "\n";
        this.prefix(is);
        this.segment(this.received, iLo, iHi, INSERTED);
        if (!singleLine) this.out += "\n";
    }

    modified(rLo: number, rHi: number, iLo: number, iHi: number, singleLine: boolean): void {
        const rs = singleLine ? SINGLE_LINE_REMOVED : REMOVED;
        const is = singleLine ? SINGLE_LINE_INSERTED : INSERTED;
        const removedLen = rHi - rLo;
        const insertedLen = iHi - iLo;
        const larger = Math.max(removedLen, insertedLen);
        const smaller = Math.min(removedLen, insertedLen);
        if (larger > 30 && smaller * 3 < larger) {
            this.modifiedWithoutHighlight(rLo, rHi, iLo, iHi, rs, is, singleLine);
            return;
        }
        // Without colours the character diff only shows through long-line truncation.
        if (!this.config.colors && maxLineLen(this.expected, rLo, rHi) <= this.limit && maxLineLen(this.received, iLo, iHi) <= this.limit) {
            this.modifiedWithoutHighlight(rLo, rHi, iLo, iHi, rs, is, singleLine);
            return;
        }
        const removed = this.expected.subarray(rLo, rHi);
        const insertedBytes = this.received.subarray(iLo, iHi);
        const hunks = diffChars(removed, insertedBytes);
        let deletedHighlighted = 0;
        let insertedHighlighted = 0;
        for (const h of hunks) {
            deletedHighlighted += deleted(h);
            insertedHighlighted += inserted(h);
        }
        const singlePair = indexOfByte(removed, 0x0a, 0, removed.length) < 0 && indexOfByte(insertedBytes, 0x0a, 0, insertedBytes.length) < 0;
        if (
            (deletedHighlighted > 10 && deletedHighlighted > Math.floor(removedLen / 3) * 2) ||
            (insertedHighlighted > 10 && insertedHighlighted > Math.floor(insertedLen / 3) * 2) ||
            (singlePair && hunks.length > 32 && hunks.length * 16 > Math.min(removedLen, insertedLen))
        ) {
            // More than 2/3 of one side modified, or one long line shredded: highlighting is noise.
            this.modifiedWithoutHighlight(rLo, rHi, iLo, iHi, rs, is, singleLine);
            return;
        }
        // Only possible if the inputs themselves are malformed UTF-8.
        if (hunks.some((h) => isUtf8Cont(removed, h.aLo) || isUtf8Cont(removed, h.aHi) || isUtf8Cont(insertedBytes, h.bLo) || isUtf8Cont(insertedBytes, h.bHi))) {
            this.modifiedWithoutHighlight(rLo, rHi, iLo, iHi, rs, is, singleLine);
            return;
        }

        this.prefix(rs);
        let prev = 0;
        for (const h of hunks) {
            this.nonemptySegment(removed, prev, h.aLo, REMOVED);
            this.highlighted(removed, h.aLo, h.aHi, REMOVED, REMOVED_WHITESPACE);
            prev = h.aHi;
        }
        this.nonemptySegment(removed, prev, removed.length, REMOVED);
        this.out += "\n";

        this.prefix(is);
        prev = 0;
        for (const h of hunks) {
            this.nonemptySegment(insertedBytes, prev, h.bLo, INSERTED);
            this.highlighted(insertedBytes, h.bLo, h.bHi, INSERTED, INSERTED_WHITESPACE);
            prev = h.bHi;
        }
        this.nonemptySegment(insertedBytes, prev, insertedBytes.length, INSERTED);
        if (!singleLine) this.out += "\n";
    }

    private nonemptySegment(text: Uint8Array, lo: number, hi: number, style: Style): void {
        if (lo < hi) this.segment(text, lo, hi, style);
    }

    private highlighted(text: Uint8Array, lo: number, hi: number, style: Style, whitespaceStyle: Style): void {
        if (lo === hi) return;
        // Whitespace/control-only changes are invisible in a foreground colour: they get a background.
        let blank = true;
        for (let i = lo; i < hi; i++) {
            if (!(text[i] <= 0x20 || text[i] === 0x7f)) {
                blank = false;
                break;
            }
        }
        this.segment(text, lo, hi, blank ? whitespaceStyle : style);
    }
}

/**
 * Bun's `print_diff_main`: the diff of `expected` (`-`) against `received` (`+`). With `not`,
 * only `Expected: not <expected>`. Two single-line texts print as `Expected: …`/`Received: …`;
 * otherwise rows, `@@ -l,n +l,n @@` hunk headers where unchanged lines are elided, and the
 * `- Expected  - N` / `+ Received  + N` footer. `agent` is Bun's AI-agent style (tighter
 * context and truncation).
 */
export function printDiff(received: string, expected: string, not: boolean, colors: boolean, agent: boolean): string {
    if (not) return colors ? `Expected: not ${RED}${expected}${RESET}` : `Expected: not ${expected}`;
    const receivedBytes = utf8Encode(received);
    const expectedBytes = utf8Encode(expected);
    const printer = new Printer(diffConfig(agent, colors), expectedBytes, receivedBytes);
    if (indexOfByte(receivedBytes, 0x0a, 0, receivedBytes.length) < 0 && indexOfByte(expectedBytes, 0x0a, 0, expectedBytes.length) < 0) {
        printer.modified(0, expectedBytes.length, 0, receivedBytes.length, true);
    } else {
        printer.diff(diffLines(expectedBytes, receivedBytes));
    }
    return printer.out;
}

/** `DiffFormatter::new`'s trim: one trailing and one leading newline. */
function trimOneNewline(text: string): string {
    let out = text.endsWith("\n") ? text.slice(0, -1) : text;
    if (out.startsWith("\n")) out = out.slice(1);
    return out;
}

/**
 * Bun's `DiffFormatter::new` + `Display`: both values through `prettyFormat` (no colours, quoted
 * strings), then `printDiff` in the runner's colour and agent mode.
 */
export function diffValues(received: unknown, expected: unknown, not: boolean): string {
    const receivedText = trimOneNewline(prettyFormat(received, { quoteStrings: true }));
    const expectedText = trimOneNewline(prettyFormat(expected, { quoteStrings: true }));
    return printDiff(receivedText, expectedText, not, state.colors, state.agent);
}
