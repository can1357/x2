function check(ok, what) { if (!ok) throw new Error(what); }

function textOps(s, pos, end, start, count) {
    let out;
    for (let i = 0; i < 50; ++i) {
        out = [s.startsWith('ab', pos), s.endsWith('ab', end), s.indexOf(':', pos),
               s.substr(start, count), s.at(-1), s.codePointAt(pos)];
    }
    return out.join('|');
}
check(textOps('zab:xab', 1, 3, -4, 3) === 'true|true|3|:xa|b|97', 'latin1');
check(textOps('ab', -5, 99, 99, -1) === 'true|true|-1||b|', 'clamping');
check(textOps('x😀Ω', 1, 3, 2, 1) === 'false|false|-1|\ude00|Ω|128512', 'UTF-16');
function search(s, needle, pos) {
    let result = 0;
    for (let i = 0; i < 60; ++i) result += s.indexOf(needle, pos);
    return result;
}
check(search("alphabet", "pha", 0) === 120, "dynamic substring");
check(search("alphabet", "", 50) === 480, "empty needle clamps past the end");
function positioned(hay, needle, pos) {
    let sum = 0;
    for (let i = 0; i < 60; i++) {
        if (hay.startsWith(needle, pos)) sum++;
        if (hay.endsWith(needle, pos + needle.length)) sum++;
    }
    return sum;
}
check(positioned("a😀tail","\\ude00",2) === 0, "literal backslash");
check(positioned("a😀tail","\ude00",2) === 120 && positioned("a😀tail","t",3) === 120, "positioned UTF-16 affixes");
check(positioned("abc","",9000) === 120 && positioned("abc","b",-5) === 0, "affix position clamps");
check(search("x😀tail", "\\ude00t", -10) === -60, "literal backslash not a surrogate");
check(search("x😀tail", "\ude00t", -10) === 120, "match may start inside a surrogate pair");
function searchFromStart(s, needle) {
    let result = 0;
    for (let i = 0; i < 60; ++i) result += s.indexOf(needle);
    return result;
}
check(searchFromStart("Ω", "long") === -60, "no candidate even without inspecting the needle");
check(searchFromStart("xyΩ", "Ω") === 120, "long-needle guard exits when a match fits");
check(searchFromStart("😀x", "\ude00x") === 60, "astral source exits BMP guard");
check(searchFromStart("", "") === 0, "empty strings have one candidate boundary");
// The slice escapes and the search result is live; neither is a one-use fold.
function cut(s, start, end) {
    let result;
    for (let i = 0; i < 50; i++) result = s.slice(start, end);
    return result;
}
function containsText(s, needle, pos) {
    let result;
    for (let i = 0; i < 50; i++) result = s.includes(needle, pos);
    return result;
}
check(cut('abΩcd', 1, 4) === 'bΩc', 'escaped BMP slice');
check(cut('😀A😀', -4, -1) === '\ude00A\ud83d', 'cut inside two pairs');
check(cut('😀', undefined, undefined) === '😀' && cut('abc', 9, -4) === '', 'slice defaults and clamps');
let cutOrder = '';
check(cut('abc', {valueOf() { cutOrder += 's'; return -2; }},
    {valueOf() { cutOrder += 'e'; return 2; }}) === 'b' && cutOrder === 'se'.repeat(50), 'coercion order');
for (const [s, needle, pos, at] of [
    ['Ω'.repeat(31) + 'x', 'x', 3, 31],
    ['Ω'.repeat(32), 'y', 0, -1],
    ['😀z😀ab', 'ab', 1, 5],
    ['😀z😀ab', 'z', 1, 2],
    ['😀z😀ab', 'z', 3, -1],
    ['x😀z', '\ude00z', 2, 2],
    ['x😀z', '', 999, 4],
    ['😀', 'x', 2 ** 40, -1],
]) {
    check(containsText(s, needle, pos) === (at >= 0) && search(s, needle, pos) === at * 60, 'UTF-16 membership: ' + at);
}
let searchOrder = '';
const coerciveNeedle = {
    get [Symbol.match]() { searchOrder += 'm'; return false; },
    toString() { searchOrder += 's'; return 'b'; },
};
check(containsText('abc', coerciveNeedle, {valueOf() { searchOrder += 'p'; return 1; }})
    && searchOrder === 'msp'.repeat(50), 'IsRegExp, ToString, position order');
const savedSlice = String.prototype.slice, savedIncludes = String.prototype.includes;
try {
    String.prototype.slice = () => 'replaced';
    String.prototype.includes = () => false;
    check(cut('abc', 0, 1) === 'replaced' && !containsText('abc', 'a', 0), 'rebound range methods');
} finally {
    String.prototype.slice = savedSlice;
    String.prototype.includes = savedIncludes;
}
let invoked = 0;
check('abcd'.substr({valueOf() { invoked++; return -2; }}) === 'cd' && invoked === 1, 'substr coercion');
try { 'abc'.startsWith(/a/); throw new Error('accepted RegExp'); } catch (e) { check(e instanceof TypeError, 'RegExp'); }

function characters(n) {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        const a = String.fromCharCode(i & 255);
        const b = String.fromCodePoint(i & 255);
        if (a === b) sum += b.codePointAt(0);
    }
    return sum;
}
check(characters(512) === 65280, 'byte cache');
check(String.fromCharCode(65537, 98) === '\x01b' && String.fromCodePoint(0x1f600) === '😀', 'outside byte range');
function hotRepeat(text, count) {
    let result;
    for (let i = 0; i < 50; i++) result = text.repeat(count);
    return result;
}
check(hotRepeat('ab', 3) === 'ababab', 'materialized repeat');
check(hotRepeat('\ude00x\ud83d', 3) === '\ude00x😀x😀x\ud83d', 'surrogate pair across repeats');
check(hotRepeat('Ω', 0) === '' && hotRepeat('😀', 1) === '😀', 'zero and one');
let conversions = 0;
check(hotRepeat('x', {valueOf() { conversions++; return 2.9; }}) === 'xx' && conversions === 50,
      'repeat must coerce the count once per call');
for (const n of [-1, 2 ** 28 + 1]) {
    try { hotRepeat('😀', n); throw new Error('accepted invalid repeat'); }
    catch (e) { check(e instanceof RangeError, 'repeat count or UTF-16 length limit'); }
}

function roundtrip(s) {
    let result;
    for (let i = 0; i < 50; i++) result = atob(btoa(s));
    return result;
}
check(roundtrip('a\x00ÿ') === 'a\x00ÿ' && atob(' /w \n') === 'ÿ', 'forgiving base64');
function decode(s) {
    let out;
    for (let i = 0; i < 50; i++) out = atob(s);
    return out;
}
check(decode('/w==') === 'ÿ', 'warm decoder');
try { decode('A'); throw new Error('accepted invalid input on trace'); }
catch (e) { check(e.name === 'InvalidCharacterError', 'decoder exit'); }
for (const [f, x] of [[atob, 'A'], [btoa, 'Ω']]) {
    try { f(x); throw new Error('accepted invalid base64'); } catch (e) { check(e.name === 'InvalidCharacterError', 'base64 exception'); }
}

function arrays(a, i) {
    let item, brand;
    for (let k = 0; k < 50; k++) { item = a.at(i); brand = Array.isArray(a); }
    return [item, brand].join('|');
}
check(arrays([1, 2, 3], -1) === '3|true' && arrays([], -1) === '|true', 'dense at');
const indexed = [3];
indexed[Symbol('catalog index')] = new Map();
function sumIndexed(a) {
    let result = 0;
    for (let i = 0; i < 64; ++i) result += a[0] + a.at(0);
    return result;
}
check(sumIndexed(indexed) === 384, 'own data with named property');
let visits = 0;
Object.defineProperty(indexed, '0', { get() { visits++; return 5; } });
check(sumIndexed(indexed) === 640 && visits === 128, 'indexed getter after dense reads');
check(arrays(new Int16Array([-3, 7]), -2) === '-3|false', 'typed at');
let holes = new Array(2);
Array.prototype[1] = 42;
try { check(arrays(holes, -1) === '42|true', 'inherited hole'); } finally { delete Array.prototype[1]; }
check((function () { return !Array.isArray(arguments); })(1), 'arguments has no array brand');
const rev = Proxy.revocable([], {}); check(Array.isArray(rev.proxy), 'proxy'); rev.revoke();
try { Array.isArray(rev.proxy); throw new Error('revoked proxy accepted'); } catch (e) { check(e instanceof TypeError, 'revoked proxy'); }

const token = {}, other = {};
const refs = [other, token, token];
check(refs.includes(token, -2) && refs.indexOf(token, 2) === 2
    && !refs.includes({}), 'dense reference identity');
function membership(xs, member) {
    let present = 0;
    for (let i=0; i<60; ++i) if (xs.includes(member)) ++present;
    return present;
}
check(membership(refs, token) === 60 && membership(refs, {}) === 0, 'includes witness may disappear');
refs[1]=other;
check(membership(refs, token) === 60, 'a moved witness is still present');
const append = {valueOf() { refs.push(arrowTarget); return 0; }};
const arrowTarget = () => {};
check(!refs.includes(arrowTarget, append) && refs.indexOf(arrowTarget) === 3,
    'fromIndex conversion must not extend the original search range');
check([BigInt('200')].includes(BigInt('200')) && [NaN].includes(NaN) && [NaN].indexOf(NaN) === -1,
    'primitive equality is not reference identity');

function integers(x) {
    let out;
    for (let i = 0; i < 50; i++) out = (Number.isInteger(x) ? 1 : 0) + (Number.isSafeInteger(x) ? 2 : 0);
    return out;
}
for (const [x, result] of [[-0,3], [0.5,0], [NaN,0], [Infinity,0], [-(2**53-1),3], [2**53,1], [{valueOf(){throw 1;}},0]])
    check(integers(x) === result, 'integer classification');
console.log('shared intrinsics ok');
