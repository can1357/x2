// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

import { escapeHTML as exported } from 'bun';

const { escapeHTML } = Bun;
function check(ok, message) { if (!ok) throw new Error(message); }
function throws(value, type, message) {
    try {
        escapeHTML(value);
    } catch (e) {
        check(e instanceof type && e.code === undefined && e.message === message, `wrong error: ${e}`);
        return;
    }
    throw new Error(`expected ${type.name}: ${message}`);
}

// Expectations probed with Bun 1.4.5.
const descriptor = Object.getOwnPropertyDescriptor(Bun, 'escapeHTML');
check(descriptor.value === exported && descriptor.writable && descriptor.enumerable && !descriptor.configurable, 'Bun property');
for (const [key, value] of [['name', 'escapeHTML'], ['length', 2]]) {
    const own = Object.getOwnPropertyDescriptor(escapeHTML, key);
    check(own.value === value && !own.writable && !own.enumerable && own.configurable, `function ${key}`);
}
check(escapeHTML() === 'undefined', 'no argument');
check(escapeHTML('<', { toString() { throw new Error('ignored argument'); } }) === '&lt;', 'extra argument');
for (const [value, expected] of [
    ['', ''], ['nothing to escape', 'nothing to escape'], ['éñÿ', 'éñÿ'], ['漢字😀', '漢字😀'],
    ['"&\'<>', '&quot;&amp;&#x27;&lt;&gt;'], ['éñÿ &', 'éñÿ &amp;'], ['漢字 "', '漢字 &quot;'],
    ['\ud800<&\udfff', '\ud800&lt;&amp;\udfff'], ['😀<\0', '😀&lt;\0'], ['&amp;', '&amp;amp;'],
    [0, '0'], [-0, '0'], [NaN, 'NaN'], [Infinity, 'Infinity'], [-123.25, '-123.25'],
    [true, 'true'], [false, 'false'], [null, 'null'], [undefined, 'undefined'],
    [1n, '1'], [42n, '42'], [-42n, '-42'], [1n << 70n, '1180591620717411303424'],
    [['<', '&'], '&lt;,&amp;'], [new String('<&'), '&lt;&amp;'],
    [{ toString() { return '<ok>'; } }, '&lt;ok&gt;'],
]) {
    check(escapeHTML(value) === expected, `expected ${expected}`);
}
const order = [];
check(escapeHTML({ toString() { order.push('string'); return {}; }, valueOf() { order.push('value'); return '<&'; } })
    === '&lt;&amp;' && order.join(',') === 'string,value', 'ordinary coercion order');
order.length = 0;
check(escapeHTML({ [Symbol.toPrimitive](hint) { order.push(hint); return '&<'; }, toString() { order.push('string'); } })
    === '&amp;&lt;' && order.join(',') === 'string', 'exotic conversion hint');
throws(Symbol('<&'), TypeError, 'Cannot convert a symbol to a string');
throws({ toString() { return Symbol(); } }, TypeError, 'Cannot convert a symbol to a string');
throws({ toString() { throw new RangeError('sentinel'); } }, RangeError, 'sentinel');
throws({ [Symbol.toPrimitive]: 3 }, TypeError, 'Symbol.toPrimitive is not a function, undefined, or null');
throws({ [Symbol.toPrimitive]() { return {}; } }, TypeError, 'Symbol.toPrimitive returned an object');
throws({ toString() { return {}; }, valueOf() { return {}; } }, TypeError, 'No default value');

function reference(text) {
    let out = '';
    for (let i = 0; i < text.length; i++) {
        switch (text[i]) {
            case '"': out += '&quot;'; break;
            case '&': out += '&amp;'; break;
            case "'": out += '&#x27;'; break;
            case '<': out += '&lt;'; break;
            case '>': out += '&gt;'; break;
            default: out += text[i];
        }
    }
    return out;
}

let state = 0x20bbdc46;
function random() {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    return state >>> 0;
}
const inputs = [];
const dense = "<a href='x'>Tom & Jerry</a>";
inputs.push(dense, dense + ' ', '漢' + dense, '😀' + dense);
for (let n = 0; n < 32; n++) inputs.push(`"&'<>${'a'.repeat(n)}"&'<>`);
for (const clean of ['é', '漢', '😀', '\ud800', '\udfff']) {
    for (let n = 0; n <= 35; n++) {
        inputs.push(clean.repeat(n), clean.repeat(n) + '<&', '\'' + clean.repeat(n) + '"');
    }
    const long = clean.repeat(256 * 1024);
    check(escapeHTML(long) === long && escapeHTML(long + '>&\'') === long + '&gt;&amp;&#x27;', 'long input');
}
for (const alphabet of ['aé\0#%"&\'<>', '漢\u0122\u0126\u0127\u013c\u013e\ud800\udfff"&\'<>', '😀\u{10022}\u{10026}\u{10027}\u{1003c}\u{1003e}"&\'<>']) {
    const points = [...alphabet];
    for (let n = 0; n < 128; n++) {
        let text = '';
        for (let i = 0, length = random() % 192; i < length; i++) text += points[random() % points.length];
        inputs.push(text);
    }
}
const cases = inputs.map(text => [text, reference(text)]);
let coerced = 0;
cases.push([{ toString() { coerced++; return '<coerced>'; } }, '&lt;coerced&gt;']);
function checkHot(cases) {
    for (let i = 0; i < cases.length; i++) {
        const pair = cases[i];
        if (escapeHTML(pair[0]) !== pair[1]) throw new Error(`escaped pattern ${i}`);
    }
}
for (let i = 0; i < 3; i++) checkHot(cases);
check(coerced === 3, 'a trace must not skip or replay object coercion');

// STDOUT: escapeHTML ok
console.log('escapeHTML ok');
