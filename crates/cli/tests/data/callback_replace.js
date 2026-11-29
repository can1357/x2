// RUN: --jit=off --baseline=off %s
// STDOUT: callback_replace.js.out

import { collect } from "py:gc";

function check(actual, expected, label) {
    if (actual !== expected) throw new Error(label + ': ' + actual + ' !== ' + expected);
}

// A plain, fixed-shape callback makes both builtin loops hot before side-effect tests.
const hot = 'ab'.repeat(192);
function mark(m, pos, text) { return m; }
check(hot.replaceAll('a', mark), hot, 'hot literal');
check(hot.replace(/a/g, mark), hot, 'hot regexp');

const text = '😀a-b-a-a-a';
const rx = /(?<letter>a)|(b)/g;
let log = '';
let count = 0;
let previous;
function visit(match, letter, b, index, input, groups) {
    "use strict";
    check(this, undefined, 'this');
    check(arguments.length, 6, 'arity');
    check(input, text, 'subject');
    check(letter, match === 'a' ? 'a' : undefined, 'capture one');
    check(b, match === 'b' ? 'b' : undefined, 'capture two');
    check(groups.letter, letter, 'named capture');
    check(Object.getPrototypeOf(groups), null, 'groups prototype');
    check(groups === previous, false, 'fresh groups');
    previous = groups;
    groups.letter = 'changed';
    if (count++ === 0) {
        check(rx.lastIndex, 0, 'matching already complete');
        collect();
        check('aba'.replace(rx, x => x + x), 'aabbaa', 'recursive replace');
        rx.lastIndex = 42;
    }
    log += 'c' + index;
    return { [Symbol.toPrimitive](hint) {
        check(hint, 'string', 'return conversion hint');
        log += 's' + index;
        return index;
    } };
}
visit.call = visit.apply = () => { throw new Error('guest call/apply'); };
check(text.replaceAll(rx, visit), '😀2-4-6-8-10', 'replaceAll regexp');
check(log, 'c2s2c4s4c6s6c8s8c10s10', 'call/coercion order');
check(rx.lastIndex, 42, 'callback writes persist');

// The literal empty pattern advances one UTF-16 unit, not one code point.
let sequence = '';
let conversions = '';
const receiver = { toString() { conversions += 'r'; return '😀😀'; } };
const search = { toString() { conversions += 'p'; return ''; } };
check(String.prototype.replaceAll.call(receiver, search, (m, i, s) => {
    check(conversions, 'rp', 'coercions precede calls and run once');
    check(m, '', 'empty needle'); check(s, '😀😀', 'coerced subject');
    sequence += i;
    return '|';
}), '|\uD83D|\uDE00|\uD83D|\uDE00|', 'empty literal');
check(sequence, '01234', 'literal offsets');
sequence = '';
check('😀😀😀'.replace(/(?:)/gu, (m, i) => { sequence += i; return '|'; }), '|😀|😀|😀|', 'unicode regexp');
check(sequence, '0246', 'unicode regexp offsets');
check(('x\uDE00').repeat(6).replaceAll('x', () => '\uD83D'), '😀'.repeat(6), 'pair across replacement boundary');

// More than six arguments requires the dynamic argument window. Public iteration
// and Function#call are not part of the builtin's callback protocol.
const wideText = 'abcd'.repeat(9);
const original = Array.prototype[Symbol.iterator];
try {
    Array.prototype[Symbol.iterator] = () => { throw new Error('guest iterator'); };
    const wide = wideText.replace(/(a)(b)(c)(d)(e)?/g, function (m, a, b, c, d, e, i, s) {
        check(arguments.length, 8, 'wide arity'); check(e, undefined, 'wide absent capture');
        check(s, wideText, 'wide subject'); check(m, a+b+c+d, 'wide captures');
        return i;
    });
    check(wide, '048121620242832', 'wide offsets');
} finally { Array.prototype[Symbol.iterator] = original; }

for (const pattern of ['a', /a/g]) {
    let calls = 0;
    const sentinel = {};
    try {
        hot.replaceAll(pattern, () => {
            if (++calls === 17) return { toString() { throw sentinel; } };
            return 'z';
        });
        throw new Error('missing abrupt completion');
    } catch (error) { check(error, sentinel, 'original exception'); }
    check(calls, 17, 'no callback replay or calls after ToString threw');
}

const raw = { toString() { throw new Error('receiver coerced before @@replace'); } };
const hook = { [Symbol.replace](r, callback) {
    check(this, hook, 'protocol receiver'); check(r, raw, 'uncoerced subject');
    check(callback, mark, 'protocol callback'); return 91;
} };
check(String.prototype.replaceAll.call(raw, hook, mark), 91, 'custom @@replace');
console.log('replace ok');
