// internal:punycode — the Punycode codec behind node:punycode and node:url.
//
// Ported from punycode.js (https://github.com/mathiasbynens/punycode.js), the
// copy Node.js bundles as lib/punycode.js; error messages, the `@` handling of
// `mapDomain` and the reported `version` match Node's bundled copy.
//
// Copyright Mathias Bynens <https://mathiasbynens.be/>
//
// Permission is hereby granted, free of charge, to any person obtaining
// a copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
//
// The above copyright notice and this permission notice shall be
// included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
// LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
// WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

export const version = "2.1.0";

const maxInt = 2147483647;
const base = 36;
const tMin = 1;
const tMax = 26;
const skew = 38;
const damp = 700;
const initialBias = 72;
const initialN = 128;
const baseMinusTMin = base - tMin;

const regexPunycode = /^xn--/;
const regexNonASCII = /[^\0-\x7F]/;
const regexSeparators = /[\x2E\u3002\uFF0E\uFF61]/g;

function overflow(): never {
	throw new RangeError("Overflow: input needs wider integers to process");
}

function invalidInput(): never {
	throw new RangeError("Invalid input");
}

function mapDomain(domain: string, fn: (label: string) => string): string {
	const parts = domain.split("@");
	let result = "";
	let rest = domain;
	if (parts.length > 1) {
		result = `${parts[0]}@`;
		rest = parts[1];
	}
	return result + rest.replace(regexSeparators, ".").split(".").map(fn).join(".");
}

function ucs2decode(input: string): number[] {
	const output: number[] = [];
	const length = input.length;
	let counter = 0;
	while (counter < length) {
		const value = input.charCodeAt(counter++);
		if (value >= 0xd800 && value <= 0xdbff && counter < length) {
			const extra = input.charCodeAt(counter++);
			if ((extra & 0xfc00) === 0xdc00) {
				output.push(((value & 0x3ff) << 10) + (extra & 0x3ff) + 0x10000);
			} else {
				output.push(value);
				counter--;
			}
		} else {
			output.push(value);
		}
	}
	return output;
}

function ucs2encode(codePoints: number[]): string {
	let out = "";
	for (const point of codePoints) out += String.fromCodePoint(point);
	return out;
}

export const ucs2 = { decode: ucs2decode, encode: ucs2encode };

function basicToDigit(codePoint: number): number {
	if (codePoint >= 0x30 && codePoint < 0x3a) return 26 + (codePoint - 0x30);
	if (codePoint >= 0x41 && codePoint < 0x5b) return codePoint - 0x41;
	if (codePoint >= 0x61 && codePoint < 0x7b) return codePoint - 0x61;
	return base;
}

function digitToBasic(digit: number): number {
	return digit + 22 + (digit < 26 ? 75 : 0);
}

function adapt(delta: number, numPoints: number, firstTime: boolean): number {
	let k = 0;
	delta = firstTime ? Math.floor(delta / damp) : delta >> 1;
	delta += Math.floor(delta / numPoints);
	for (; delta > (baseMinusTMin * tMax) >> 1; k += base) {
		delta = Math.floor(delta / baseMinusTMin);
	}
	return Math.floor(k + ((baseMinusTMin + 1) * delta) / (delta + skew));
}

/** Converts a Punycode string of ASCII symbols to a string of Unicode symbols. */
export function decode(input: string): string {
	const output: number[] = [];
	const inputLength = input.length;
	let i = 0;
	let n = initialN;
	let bias = initialBias;
	let basic = input.lastIndexOf("-");
	if (basic < 0) basic = 0;
	for (let j = 0; j < basic; ++j) {
		if (input.charCodeAt(j) >= 0x80) {
			throw new RangeError("Illegal input >= 0x80 (not a basic code point)");
		}
		output.push(input.charCodeAt(j));
	}
	for (let index = basic > 0 ? basic + 1 : 0; index < inputLength; ) {
		const oldi = i;
		for (let w = 1, k = base; ; k += base) {
			if (index >= inputLength) invalidInput();
			const digit = basicToDigit(input.charCodeAt(index++));
			if (digit >= base) invalidInput();
			if (digit > Math.floor((maxInt - i) / w)) overflow();
			i += digit * w;
			const t = k <= bias ? tMin : k >= bias + tMax ? tMax : k - bias;
			if (digit < t) break;
			const baseMinusT = base - t;
			if (w > Math.floor(maxInt / baseMinusT)) overflow();
			w *= baseMinusT;
		}
		const out = output.length + 1;
		bias = adapt(i - oldi, out, oldi === 0);
		if (Math.floor(i / out) > maxInt - n) overflow();
		n += Math.floor(i / out);
		i %= out;
		output.splice(i++, 0, n);
	}
	return ucs2encode(output);
}

/** Converts a string of Unicode symbols to a Punycode string of ASCII-only symbols. */
export function encode(text: string): string {
	const output: string[] = [];
	const input = ucs2decode(text);
	const inputLength = input.length;
	let n = initialN;
	let delta = 0;
	let bias = initialBias;
	for (const currentValue of input) {
		if (currentValue < 0x80) output.push(String.fromCharCode(currentValue));
	}
	const basicLength = output.length;
	let handledCPCount = basicLength;
	if (basicLength) output.push("-");
	while (handledCPCount < inputLength) {
		let m = maxInt;
		for (const currentValue of input) {
			if (currentValue >= n && currentValue < m) m = currentValue;
		}
		const handledCPCountPlusOne = handledCPCount + 1;
		if (m - n > Math.floor((maxInt - delta) / handledCPCountPlusOne)) overflow();
		delta += (m - n) * handledCPCountPlusOne;
		n = m;
		for (const currentValue of input) {
			if (currentValue < n && ++delta > maxInt) overflow();
			if (currentValue === n) {
				let q = delta;
				for (let k = base; ; k += base) {
					const t = k <= bias ? tMin : k >= bias + tMax ? tMax : k - bias;
					if (q < t) break;
					const qMinusT = q - t;
					const baseMinusT = base - t;
					output.push(String.fromCharCode(digitToBasic(t + (qMinusT % baseMinusT))));
					q = Math.floor(qMinusT / baseMinusT);
				}
				output.push(String.fromCharCode(digitToBasic(q)));
				bias = adapt(delta, handledCPCountPlusOne, handledCPCount === basicLength);
				delta = 0;
				++handledCPCount;
			}
		}
		++delta;
		++n;
	}
	return output.join("");
}

/** Converts the Punycode labels (`xn--…`) of a domain name or email address to Unicode. */
export function toUnicode(input: string): string {
	return mapDomain(input, (label) => (regexPunycode.test(label) ? decode(label.slice(4).toLowerCase()) : label));
}

/** Converts the non-ASCII labels of a domain name or email address to Punycode (`xn--…`). */
export function toASCII(input: string): string {
	return mapDomain(input, (label) => (regexNonASCII.test(label) ? `xn--${encode(label)}` : label));
}

export default { version, ucs2, decode, encode, toASCII, toUnicode };
