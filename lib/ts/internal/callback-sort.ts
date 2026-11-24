// The classic timsort policy of objects::list::timsort_by (JsOrder::CLASSIC).
// The native builtin snapshots present, defined values and owns all receiver writes.
// These lists are private. grow() makes own data slots without any prototype lookup;
// thereafter every indexed access is in bounds, even with an inconsistent comparator.
type Items = unknown[];
// As in Array.sort's TS signature. At runtime the result is arbitrary: every
// comparison below performs the specified unary ToNumber (which may call JS or throw).
type Compare = (a: unknown, b: unknown) => number;
type Grow = (items: Items, length: number) => void;

// Detect a natural run. Reverse only a strictly descending run (never reverse ties).
// Extend a short run by binary insertion to the right of equal elements.
function nextRun(v: Items, cmp: Compare, start: number, end: number, minRun: number): number {
    if (start + 1 === end) return end;
    const down = +cmp(v[start + 1], v[start]) < 0;
    let stop = start + 2;
    while (stop < end && (+cmp(v[stop], v[stop - 1]) < 0) === down) stop++;
    if (down) {
        for (let a = start, b = stop - 1; a < b; a++, b--) {
            const t = v[a];
            v[a] = v[b];
            v[b] = t;
        }
    }
    const force = start + minRun < end ? start + minRun : end;
    while (stop < force) {
        const pivot = v[stop];
        let lo = start, hi = stop;
        while (lo < hi) {
            const mid = lo + ((hi - lo) >>> 1);
            if (+cmp(pivot, v[mid]) < 0) hi = mid;
            else lo = mid + 1;
        }
        for (let i = stop; i > lo; i--) v[i] = v[i - 1];
        v[lo] = pivot;
        stop++;
    }
    return stop;
}

// For upper bounds use !less(key, item), not cmp(item, key) <= 0. Orientation,
// ToNumber, and treating NaN as a tie are all observable to JS.
function before(cmp: Compare, item: unknown, key: unknown, upper: boolean): boolean {
    return upper ? !(+cmp(key, item) < 0) : +cmp(item, key) < 0;
}

// Find the first slot not before key, using the same exponential probes from hint
// and subsequent binary search as gallop_left / gallop_right in the native driver.
function gallop(cmp: Compare, key: unknown, v: Items, base: number, n: number, hint: number, upper: boolean): number {
    let last = 0, offset = 1;
    if (before(cmp, v[base + hint], key, upper)) {
        const limit = n - hint;
        while (offset < limit && before(cmp, v[base + hint + offset], key, upper)) {
            last = offset;
            offset = 2 * offset + 1;
        }
        last += hint;
        offset = hint + (offset < limit ? offset : limit);
    } else {
        const limit = hint + 1;
        while (offset < limit && !before(cmp, v[base + hint - offset], key, upper)) {
            last = offset;
            offset = 2 * offset + 1;
        }
        const hi = hint - last;
        last = hint - (offset < limit ? offset : limit);
        offset = hi;
    }
    last++;
    while (last < offset) {
        const mid = last + ((offset - last) >>> 1);
        if (before(cmp, v[base + mid], key, upper)) last = mid + 1;
        else offset = mid;
    }
    return offset;
}

// Merge [start, mid) and [mid, end). Copy the shorter run into reusable scratch and
// walk towards the longer run: forwards for a left scratch run, backwards for a right
// one. In both directions comparisons have the same actual arguments (right, left).
function merge(v: Items, cmp: Compare, scratch: Items, grow: Grow, start: number, mid: number, end: number, minGallop: number): number {
    start += gallop(cmp, v[mid], v, start, mid - start, 0, true);
    if (start === mid) return minGallop;
    let na = mid - start;
    let nb = gallop(cmp, v[mid - 1], v, mid, end - mid, end - mid - 1, false);
    if (nb === 0) return minGallop;

    const forward = na <= nb;
    const size = forward ? na : nb;
    const from = forward ? start : mid;
    if (scratch.length < size) grow(scratch, size);
    for (let k = 0; k < size; k++) scratch[k] = v[from + k];
    const a = forward ? scratch : v, b = forward ? v : scratch;
    const step = forward ? 1 : -1;
    let i = forward ? 0 : mid - 1, j = forward ? mid : nb - 1;
    let dst = forward ? start : mid + nb - 1;
    // Trimming already proved the first winning side, and where the last item of the
    // shorter run belongs. Stop on that last item or exhaustion of the longer run.
    const stopA = forward ? 1 : 0, stopB = forward ? 0 : 1;
    if (forward) { v[dst++] = b[j++]; nb--; }
    else { v[dst--] = a[i--]; na--; }

    merging: while (na > stopA && nb > stopB) {
        let winsA = 0, winsB = 0;
        while (true) {
            if ((+cmp(b[j], a[i]) < 0) === forward) {
                v[dst] = b[j]; dst += step; j += step; nb--;
                if (nb === stopB) break merging;
                winsB++; winsA = 0;
                if (winsB >= minGallop) break;
            } else {
                v[dst] = a[i]; dst += step; i += step; na--;
                if (na === stopA) break merging;
                winsA++; winsB = 0;
                if (winsA >= minGallop) break;
            }
        }
        minGallop++;
        do {
            if (minGallop > 1) minGallop--;
            const cutA = gallop(cmp, b[j], a, forward ? i : start, na, forward ? 0 : na - 1, true);
            winsA = forward ? cutA : na - cutA;
            for (let k = 0; k < winsA; k++) { v[dst] = a[i]; dst += step; i += step; }
            na -= winsA;
            if (na <= stopA) break merging;
            v[dst] = b[j]; dst += step; j += step; nb--;
            if (nb === stopB) break merging;
            const cutB = gallop(cmp, a[i], b, forward ? j : 0, nb, forward ? 0 : nb - 1, false);
            winsB = forward ? cutB : nb - cutB;
            for (let k = 0; k < winsB; k++) { v[dst] = b[j]; dst += step; j += step; }
            nb -= winsB;
            if (nb <= stopB) break merging;
            v[dst] = a[i]; dst += step; i += step; na--;
            if (na === stopA) break merging;
        } while (winsA >= 7 || winsB >= 7);
        minGallop++;
    }
    if (forward) {
        if (na === 1) while (nb-- > 0) v[dst++] = b[j++];
        while (na-- > 0) v[dst++] = a[i++];
    } else {
        if (nb === 1) while (na-- > 0) v[dst--] = a[i--];
        while (nb-- > 0) v[dst--] = b[j--];
    }
    return minGallop;
}

export function sortValues(v: Items, cmp: Compare, grow: Grow): void {
    const end = v.length;
    let minRun = end, carry = 0, levels = 0;
    while (minRun >= 64) {
        carry |= minRun & 1;
        minRun = minRun >>> 1;
        levels++;
    }
    minRun += carry;
    let pos = nextRun(v, cmp, 0, end, minRun);
    if (pos === end) return; // sorted, reversed, or a single insertion-sorted run

    // With the classic invariants every two pending runs more than double in size;
    // allow for the terminal short run and the newly pushed run before collapse.
    const bounds: number[] = [], scratch: Items = [];
    grow(bounds, 2 * levels + 6);
    bounds[0] = 0; bounds[1] = pos;
    let count = 1, minGallop = 7;
    while (pos < end) {
        pos = nextRun(v, cmp, pos, end, minRun);
        bounds[++count] = pos;
        while (count > 1) {
            let p = count - 2;
            const right = bounds[p + 2] - bounds[p + 1];
            const left = bounds[p + 1] - bounds[p];
            const prev = p > 0 ? bounds[p] - bounds[p - 1] : 0;
            if (pos === end || (p > 0 && prev <= left + right)
                || (p > 1 && bounds[p - 1] - bounds[p - 2] <= prev + left)) {
                if (p > 0 && prev < right) p--;
            } else if (left > right) {
                break;
            }
            minGallop = merge(v, cmp, scratch, grow, bounds[p], bounds[p + 1], bounds[p + 2], minGallop);
            for (let k = p + 1; k < count; k++) bounds[k] = bounds[k + 1];
            count--;
        }
    }
}
