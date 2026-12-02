// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

import * as bytes from 'internal:buffer';
import { Buffer } from 'node:buffer';

function equal(actual, expected, what) {
    if (actual !== expected) throw new Error(`${what}: ${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
}
const hex = data => Buffer.from(data).toString('hex');
const mixed = 'é漢🙂\ud800x\udc00';
const malformed = Uint8Array.of(0xef, 0xbb, 0xbf, 0xe2, 0x82, 65, 0xf0, 0x80, 0x80, 0xaf);
const textCases = [
    ['', 0], ['hello ASCII', 11], ['olé', 4], ['é'.repeat(65), 130],
    ['漢'.repeat(63), 189], ['é'.repeat(17) + '漢'.repeat(41), 157],
    ['漢'.repeat(15) + '\ud800漢\udc00', 54], ['ø'.repeat(31) + '🙂' + '中', 69], [mixed, 16],
];
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const keepBOM = new TextDecoder('utf-8', { ignoreBOM: true });
const west = new TextDecoder('latin1');
const utf16be = new TextDecoder('utf-16be');
const utf16le = new TextDecoder('utf-16le');

function lengths(text, size) {
    for (let i = 0; i < 16; i++) {
        equal(Buffer.byteLength(text), size, 'Buffer.byteLength');
        equal(bytes.utf8ByteLength(text), size, 'native UTF-8 length');
    }
}
for (const [text, size] of textCases) lengths(text, size);

function textDecode(a, b) {
    for (let i = 0; i < 16; i++) {
        equal(a.toString('utf8', 3), '�A����', 'Buffer decode');
        equal(a.toString('utf8', 4, 6), '�A', 'sliced invalid UTF-8');
        equal(a.toString('utf8', 9, 2), '', 'reversed interval');
        equal(decoder.decode(b), '�A����', 'TextDecoder replacement and BOM');
        equal(keepBOM.decode(b), '\ufeff�A����', 'TextDecoder ignoreBOM');
        equal(bytes.decodeUtf8(b, -4, 6, false, true), '�A', 'native clamped decode');
    }
}
textDecode(Buffer.from(malformed), malformed);
for (const input of [malformed.buffer, new DataView(malformed.buffer, 3)]) {
    equal(decoder.decode(input), '�A����', 'native non-typed view fallback');
}
let bad;
try { new TextDecoder('utf-8', { fatal: true }).decode(malformed); } catch (e) { bad = e; }
equal(bad instanceof TypeError, true, 'fatal error type');
equal(bad.code, 'ERR_ENCODING_INVALID_ENCODED_DATA', 'fatal error code');
equal(bad.message, 'The encoded data was not valid for encoding utf-8', 'fatal error message');
const streaming = new TextDecoder();
equal(streaming.decode(Uint8Array.of(0xef), { stream: true }), '', 'partial BOM');
equal(streaming.decode(Uint8Array.of(0xbb, 0xbf, 0xe2, 0x82), { stream: true }), '', 'partial UTF-8 after BOM');
equal(streaming.decode(Uint8Array.of(0xac)), '€', 'completed euro sign');
equal(streaming.decode(Uint8Array.of(0xef, 0xbb, 0xbf, 65)), 'A', 'BOM resets');
equal(streaming.decode(Uint8Array.of(0xe0, 0x80), { stream: true }), '��', 'invalid prefix does not remain pending');
equal(streaming.decode(), '', 'invalid prefix was already consumed');
const partial = Uint8Array.of(65, 0xe2, 0x82);
for (let i = 0; i < 16; i++) equal(bytes.utf8CompleteLength(partial), 1, 'UTF-8-complete prefix');

function textEncode(text, dest) {
    for (let i = 0; i < 16; i++) {
        const result = encoder.encodeInto(text, dest);
        equal(result.read, 3, 'UTF-16 units read');
        equal(result.written, 5, 'UTF-8 bytes written');
        equal(hex(dest), '61f09f998258', 'no partial scalar');
        const pair = bytes.encodeUtf8Into('é', dest, 4);
        equal(pair[0], 1, 'native encodeInto read');
        equal(pair[1], 2, 'native encodeInto written');
        equal(hex(dest), '61f09f99c3a9', 'encodeInto destination offset');
        dest[5] = 88;
    }
}
textEncode('a🙂é', Uint8Array.of(88, 88, 88, 88, 88, 88));
const dataViewDest = new DataView(new ArrayBuffer(4));
equal(encoder.encodeInto('éx', dataViewDest).written, 3, 'native DataView destination');
equal(hex(dataViewDest.buffer), 'c3a97800', 'DataView receives UTF-8 bytes');
let sourceCoerced = false;
try {
    encoder.encodeInto({ toString() { sourceCoerced = true; return 'hi'; } }, new ArrayBuffer(2));
    throw new Error('an ArrayBuffer is not an output view');
} catch (e) {
    equal(e instanceof TypeError && e.message === 'Expected Uint8Array', true, 'invalid encodeInto destination');
}
equal(sourceCoerced, true, 'encodeInto coerces text before checking destination');
function encodings(text, high, be, le) {
    for (let i = 0; i < 16; i++) {
        equal(hex(encoder.encode(text)), 'c3a9e6bca2f09f9982efbfbd78efbfbd', 'TextEncoder replaces lone surrogates');
        equal(hex(Buffer.from(text)), 'c3a9e6bca2f09f9982efbfbd78efbfbd', 'Buffer UTF-8 encoder');
        equal(hex(Buffer.from(text, 'latin1')), 'e9223d42007800', 'Latin-1 narrows each UTF-16 unit');
        equal(hex(Buffer.from(text, 'utf16le')), 'e900226f3dd842de00d8780000dc', 'UTF-16 encoder');
        equal(high.toString('latin1'), '\u0080ÿA', 'Latin-1 decoder');
        equal(high.toString('ascii'), '\0\x7fA', 'ASCII masks the high bit');
        equal(west.decode(high), '€ÿA', 'WHATWG Latin-1 is Windows-1252');
        equal(utf16be.decode(be), 'A�', 'UTF-16BE with BOM and lone surrogate');
        equal(utf16le.decode(le), 'A�', 'UTF-16LE with odd final byte');
        equal(Buffer.from('aGVsbG8_', 'base64url').toString('base64'), 'aGVsbG8/', 'base64 decode/encode');
        equal(Buffer.from('00ff5bz', 'hex').toString('hex'), '00ff5b', 'hex decode/encode');
    }
}
encodings(mixed, Buffer.from([128, 255, 65]), Uint8Array.of(0xfe, 0xff, 0, 65, 0xd8, 0, 0), Uint8Array.of(0xff, 0xfe, 65, 0, 66));

const hay = Buffer.from('éneedle🙂needleé');
const needle = Buffer.from('needle');
function search(a, b) {
    for (let i = 0; i < 16; i++) {
        equal(a.indexOf('needle'), 2, 'ASCII string needle');
        equal(a.lastIndexOf('needle'), 12, 'reverse ASCII string needle');
        equal(a.indexOf('🙂', -14), 8, 'UTF-8 needle with negative offset');
        equal(a.lastIndexOf('é', -3), 0, 'reverse UTF-8 needle');
        equal(a.indexOf('\ud800'), -1, 'needle lone surrogate');
        equal(a.indexOf(b, 4), 12, 'buffer needle at an offset');
        equal(a.includes(b, 12), true, 'includes buffer');
        equal(a.includes('needle', 13), false, 'includes beyond last match');
        equal(bytes.indexOf(a, b, 0), 2, 'native buffer needle');
        equal(bytes.lastIndexOf(a, 'needle', 100), 12, 'native string needle');
        equal(a.indexOf('', 100), a.length, 'empty needle at the end');
    }
}
search(hay, needle);
const longNeedle = 'é漢'.repeat(40);
equal(Buffer.from('aaa' + longNeedle).indexOf(longNeedle), 3, 'long UTF-8 needle');
equal(Buffer.from('ØxA', 'utf16le').indexOf('A', 1, 'utf16le'), 4, 'UTF-16 aligned search');

function compare(a, same, other, prefix) {
    for (let i = 0; i < 16; i++) {
        equal(a.equals(same), true, 'equal buffers');
        equal(a.compare(other), -1, 'unsigned byte ordering');
        equal(Buffer.compare(other, a), 1, 'reverse order');
        equal(Buffer.compare(a, prefix), 1, 'proper prefix');
        equal(bytes.compare(a, new DataView(same.buffer)), 0, 'native DataView compare');
    }
}
compare(Buffer.from([0, 127]), Uint8Array.of(0, 127), Buffer.from([0, 255]), Buffer.from([0]));
function copies(a, dst, alias) {
    for (let i = 0; i < 16; i++) {
        a.set(alias);
        equal(a.copy(a, 2, 0, 6), 6, 'overlapping forward copy');
        equal(a.toString(), '0101234589', 'overlapping forward result');
        equal(a.copy(a, 0, 3, 200), 7, 'overlapping backward copy');
        equal(a.toString(), '1234589589', 'overlapping backward result');
        equal(a.copy(dst, 1, 0, 100), 3, 'copy truncated at destination end');
        equal(a.copy(dst, 20), 0, 'copy beyond destination');
        equal(a.copy(dst, 0, 5, 2), 0, 'copy reversed interval');
        equal(dst.toString(), 'x123', 'copy left prefix untouched');
    }
}
copies(Buffer.alloc(10), Buffer.from('xxxx'), Buffer.from('0123456789'));
const copySource = Buffer.from('0123456789');
const copyTarget = Buffer.alloc(8);
equal(copySource.copy(copyTarget, 1.9, 1.9, 5.9), 4, 'copy floors offsets');
equal(hex(copyTarget), '0031323334000000', 'fractional copy result');
const offsets = [];
try {
    copySource.copy(copyTarget, { valueOf() { offsets.push('target'); return 0; } },
        { valueOf() { offsets.push('start'); return 11; } }, { valueOf() { offsets.push('end'); return 3; } });
    throw new Error('copy should reject a start after the end');
} catch (e) {
    equal(e instanceof RangeError, true, 'copy range error type');
    equal(e.code, 'ERR_OUT_OF_RANGE', 'copy range error code');
    equal(e.message, 'The value of \"sourceStart\" is out of range. It must be >= 0 && <= 10. Received 11', 'copy range error message');
}
equal(offsets.join(','), 'target,start', 'copy stops coercing after an invalid index');
try {
    copySource.copy(null, { valueOf() { offsets.push('wrong'); return 0; } });
    throw new Error('an invalid copy destination should throw');
} catch (e) {
    equal(e instanceof TypeError && e.code === 'ERR_INVALID_ARG_TYPE'
        && e.message === 'The "target" argument must be an instance of Buffer or Uint8Array. Received null', true, 'invalid copy destination');
}
equal(offsets.join(','), 'target,start', 'copy checks the destination before coercing offsets');
equal(Buffer.alloc(10, 'é').toString('hex'), 'c3a9c3a9c3a9c3a9c3a9', 'repeated encoded fill');
const aliased = Uint8Array.of(0, 1, 2, 3, 4, 5, 6);
const pattern = aliased.subarray(0, 3);
for (let i = 0; i < 16; i++) {
    aliased.set([0, 1, 2, 3, 4, 5, 6]);
    equal(bytes.fillPattern(aliased, pattern, 2, 6) === aliased, true, 'fill returns destination');
    equal(hex(aliased), '00010001020006', 'aliased fill repeats original pattern');
}

const raw = new ArrayBuffer(4);
const view = new Uint8Array(raw);
view.set([97, 98, 99, 100]);
const empty = new Uint8Array(raw, 0, 0);
function repeatDecode(input) {
    let last;
    for (let i = 0; i < 16; i++) last = decoder.decode(input);
    return last;
}
function repeatEmptySearch(input) {
    let last;
    for (let i = 0; i < 16; i++) last = bytes.indexOf(input, '');
    return last;
}
function repeatWrite(input) {
    let last;
    for (let i = 0; i < 16; i++) last = encoder.encodeInto('abcd', input).written;
    return last;
}
equal(repeatDecode(view), 'abcd', 'attached decode');
equal(repeatEmptySearch(empty), 0, 'attached empty search');
equal(repeatWrite(view), 4, 'attached encoding');
raw.transfer();
equal(repeatDecode(view), '', 'detach after recording a decode');
equal(repeatEmptySearch(empty), -1, 'detach after recording a zero-length view');
equal(repeatWrite(view), 0, 'detach after recording a write');
const resizable = new ArrayBuffer(4, { maxByteLength: 8 });
const bounded = new Uint8Array(resizable, 2, 2);
bounded.set([97, 98]);
equal(repeatDecode(bounded), 'ab', 'fixed slice in resizable buffer');
resizable.resize(1);
equal(repeatDecode(bounded), '', 'fixed slice out of bounds after recording');
resizable.resize(8);
const tracking = new Uint8Array(resizable);
tracking.set([97, 98]);
equal(repeatDecode(tracking), 'ab\0\0\0\0\0\0', 'length-tracking native fallback');
const order = [];
equal(bytes.decodeUtf8(Uint8Array.of(97, 98, 99), { valueOf() { order.push('start'); return 1; } },
    { valueOf() { order.push('end'); return 2; } }), 'b', 'coerced native offsets');
equal(order.join(','), 'start,end', 'offset coercion order');

// STDOUT: buffer codecs ok
console.log('buffer codecs ok');
