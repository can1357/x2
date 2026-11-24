// Native discovery owns the search protocol. Only dense private slots cross into
// these loops; every callback result is ToString'd before the next invocation.
export function replaceLiteral(callback, parts, search, subject) {
    const n = parts.length;
    for (let i = 1; i < n; i += 2) {
        parts[i] = `${callback(search, parts[i], subject)}`;
    }
}

// Rows are [unmatched text, ...callback arguments], followed by the unmatched tail.
// Compact leftwards into alternating unchanged text and replacement strings.
export function replaceMatches(callback, parts, arity) {
    const last = parts.length - 1;
    let out = 0;
    for (let i = 0; i < last; i += arity + 1) {
        parts[out++] = parts[i];
        let result;
        if (arity === 3) result = callback(parts[i + 1], parts[i + 2], parts[i + 3]);
        else if (arity === 4) result = callback(parts[i + 1], parts[i + 2], parts[i + 3], parts[i + 4]);
        else if (arity === 5) result = callback(parts[i + 1], parts[i + 2], parts[i + 3], parts[i + 4], parts[i + 5]);
        else result = callback(parts[i + 1], parts[i + 2], parts[i + 3], parts[i + 4], parts[i + 5], parts[i + 6]);
        parts[out++] = `${result}`;
    }
    parts[out] = parts[last];
}

// Each odd slot is an unmapped arguments object, with the VM's own intrinsic
// iterator. Spread does not consult a guest array or an iterator prototype.
export function replaceWide(callback, parts) {
    const n = parts.length;
    for (let i = 1; i < n; i += 2) {
        parts[i] = `${callback(...parts[i])}`;
    }
}
