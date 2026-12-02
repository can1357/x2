// RUN: --jit=off --baseline=off %s python
// RUN: --jit=off --baseline=always %s python
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s python
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress --gc-verify %s python
// STDOUT: string concatenation ok

function check(ok, label) { if (!ok) throw new Error(label); }

function lengths(n, a, b) {
    let total = 0;
    for (let i = 0; i < n; i++) total += (i & 1 ? a : a + b).length;
    return total;
}

function compare(n, a, b, same, after) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (a + b === same) total += 1;
        if (after > a + b) total += 2;
        if (a + b !== after) total += 4;
    }
    return total;
}

function template(n, a, b, c, expected) {
    let count = 0;
    for (let i = 0; i < n; i++) {
        const joined = `${a}${b}${c}`;
        if (joined === expected) count += joined.charCodeAt(1);
        if (`${a}:${b}:${c}`.length === expected.length + 2) count++;
    }
    return count;
}

for (let pass = 0; pass < 12; pass++) {
    check(lengths(80, 'abcdefghijklmnopqrstuvwxyz!', ' ') === 2200, 'Latin-1 length');
    check(lengths(80, 'é界\ud83d', '\ude42') === 280, 'surrogate seam length');
    check(lengths(80, '🙂😃', '😃🙂') === 480, 'multiple astrals length');
    check(compare(48, 'é', 'x', 'éx', 'éy') === 336, 'Latin-1 comparisons');
    check(compare(48, 'é\ud83d', '\ude42', 'é🙂', 'é\ue000') === 336, 'UTF-16 order');
    check(compare(48, '', '界', 'not equal', '亞') === 192, 'comparison after a type/length change');
    check(template(48, 'é', '\ud83d', '\ude42', 'é🙂') === 48 * (0xd83d + 1), 'template joins halves');
    check(template(48, 'é', '界', '🙂', 'é界🙂') === 48 * (0x754c + 1), 'template mixed widths');
}

function extend(initial, piece, start, end) {
    let i = start;
    let text = initial;
    for (; i < end; i++) text += piece;
    return [text, i];
}

function chain(n, a, b, c) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const joined = a + (b + c);
        total += joined.charCodeAt(1);
    }
    return total;
}

for (let pass = 0; pass < 12; pass++) {
    const [regular, end] = extend('p', '12345678', -11, 278);
    check(end === 278 && regular === 'p' + '12345678'.repeat(289), 'partial batch and live counter');
    const [wide, wideEnd] = extend('é', '界🙂', 47, 309);
    check(wideEnd === 309 && wide === 'é' + '界🙂'.repeat(262), 'batched widening');
    const [empty, emptyEnd] = extend('keep', '', 0, 259);
    check(empty === 'keep' && emptyEnd === 259, 'empty append preserves the counter');
    const [fraction, fractionEnd] = extend('p', 'x', 0, 24.25);
    check(fraction === 'p' + 'x'.repeat(25) && fractionEnd === 25, 'fractional bounds replay');
    const split = '\ude42\ud83d';
    check(extend('', split, 0, 261)[0] === split.repeat(261), 'surrogate seams replay');
    check(chain(80, 'é', '\ud83d', '\ude42') === 80 * 0xd83d, 'right-nested concat');
}

function retain(n, left, pieces, suffix) {
    const joined = new Array(n);
    const formatted = new Array(n);
    for (let i = 0; i < n; i++) {
        const part = pieces[i & 7];
        joined[i] = left + part;
        formatted[i] = `${suffix}${part}${left}`;
    }
    return [joined, formatted];
}

const pieces = ['abcde', '12345', 'éçÿñÄ', 'wxyz0', 'a', '界', '🙂', '\0A\0B\0'];
const left = 'abcdefghijklmnopqrstuvwxyz!';
for (let run = 0; run < 12; run++) {
    const [joined, formatted] = retain(80, left, pieces, '$');
    for (let i = 0; i < 80; i++) {
        const part = pieces[i & 7];
        check(joined[i].slice(27) === part && joined[i].slice(0, 27) === left, 'retained concat');
        check(formatted[i].slice(1, -27) === part && formatted[i].slice(-27) === left, 'retained template');
        check(formatted[i].startsWith('$') && joined[i].indexOf(part, 27) === 27, 'payload boundaries');
        check(new Map([[joined[i], i]]).get([left, part].join('')) === i, 'fresh hash');
    }
}

function retainWidths(left, right, n, edited) {
    const rows = new Array(n);
    for (let i = 0; i < n; i++) {
        const a = i >= 80 && edited ? edited[(i - 80) & 7] : left[i & 7];
        rows[i] = a + right[i & 7];
    }
    return rows;
}

const shortLeft = ['wx', 'wxy', 'éç', '', 'xy\0', 'w', 'abcde', 'abcdef'];
const shortRight = ['_', '-', ':', 'q', 'r', 'xy', 'é', 'Z'];
const wideLeft = ['1234567', '界', '123456789012345678901234567890123456789', 'é', '', '🌿', 'w\0', 'xyz'];
for (let run = 0; run < 6; run++) {
    const rows = retainWidths(shortLeft, shortRight, 112, wideLeft);
    for (let i = 0; i < rows.length; i++) {
        const a = i < 80 ? shortLeft[i & 7] : wideLeft[(i - 80) & 7];
        check(rows[i] === [a, shortRight[i & 7]].join(''), 'runtime offsets and general-width side exits');
    }
}

function retainClass(left, right, count) {
    const rows = new Array(count);
    for (let i = 0; i < count; i++) {
        const a = left[i & 7], b = right[i & 7];
        rows[i] = `${a}:${b}${a}${b}`;
    }
    return rows;
}
const mediumLeft = ['xyzq', 'éç', 'abcdef', 'abcde', 'xyz123', 'é\0', 'abcdefg', ''];
const mediumRight = ['abcdefg', 'wxyz0', 'abcde', 'xyz123', 'xyz123', 'w', 'xyz123', '界'];
for (let run = 0; run < 6; run++) {
    const rows = retainClass(mediumLeft, mediumRight, 96);
    for (let i = 0; i < rows.length; i++) {
        const a = mediumLeft[i & 7], b = mediumRight[i & 7];
        check(rows[i] === [a, ':', b, a, b].join(''), 'packed class boundaries and wide parts');
    }
}

function widthsOnExit(n, stop, left, right) {
    let count = 0;
    for (let i = 0; i < n; i++) {
        const joined = left[i & 7] + right[i & 7];
        if (i === stop) return joined;
        count += joined.length;
    }
    return count;
}
let widthCount = 0;
for (let i = 0; i < 8; i++) widthCount += shortLeft[i].length + shortRight[i].length;
for (let run = 0; run < 12; run++) {
    check(widthsOnExit(128, -1, shortLeft, shortRight) === 16 * widthCount, 'mixed-width sunk length');
    const stop = 104 + (run & 7);
    check(widthsOnExit(128, stop, shortLeft, shortRight) === [shortLeft[stop & 7], shortRight[stop & 7]].join(''),
        'mixed-width join from an exit snapshot');
}

function joinedOnExit(n, stop, a, b) {
    for (let i = 0; i < n; i++) {
        const joined = a + b;
        if (i === stop) return joined;
    }
    return '';
}
for (let run = 0; run < 12; run++) {
    check(joinedOnExit(128, 77, left, 'abcde') === 'abcdefghijklmnopqrstuvwxyz!abcde', 'joined string on side exit');
    check(joinedOnExit(128, 31, 'øx', '\0é') === 'øx\0é', 'Latin-1 string on side exit');
}

function build(n, piece) {
    let text = '';
    let old = '';
    for (let i = 0; i < n; i++) {
        text += piece;
        if (i === 511) old = text;
    }
    return [text, old];
}

const piece = '01234567';
const [text, old] = build(131072, piece);
check(text.length === 1048576 && text === piece.repeat(131072), 'full MiB');
check(old === piece.repeat(512), 'old immutable prefix');
const branch = old + 'é界' + '🙂';
check(branch.length === 4100 && text.charCodeAt(4096) === 48, 'forked prefix');
check(branch.charCodeAt(4098) === 0xd83d && branch.charCodeAt(4099) === 0xde42, 'astral units');
check(branch.slice(4094) === '67é界🙂' && branch.indexOf('界\ud83d') === 4097, 'slice and search');
const map = new Map([[branch, 'fork'], [text, 'full']]);
check(map.get(piece.repeat(512) + 'é界🙂') === 'fork', 'UTF-16 Map key');
check(map.get(piece.repeat(131072)) === 'full', 'large Map key');

const mixed = build(8192, 'aé界🙂')[0];
check(mixed.length === 40960 && mixed.slice(-5) === 'aé界🙂', 'wide accumulation');

if (process.argv.includes('python')) {
    const { verify_concat, raw_halves, has_unmerged_halves } = await import('./string_concat_speed_interop.py');
    check(verify_concat(branch) === '67é界🙂', 'Python reads a concatenated str');
    function group(n, a, b, raw) {
        let joined = '';
        for (let i = 0; i < n; i++) joined = (a + b) + raw;
        return joined;
    }
    const raw = raw_halves();
    for (let i = 0; i < 12; i++)
        check(has_unmerged_halves(group(80, '\ud83d', '\ude42', raw)), 'a seam does not normalize a later operand');
}
console.log('string concatenation ok');
