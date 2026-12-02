// node:url — the WHATWG URL Standard (`URL`, `URLSearchParams`) and Node's
// legacy `url.parse`/`format`/`resolve` API.
//
// The URL parser is adapted from whatwg-url v14.2.0 (MIT, Copyright (c) Sebastian
// Mayr); the API classes, file-URL helpers and the legacy API are ported from
// Node.js lib/internal/url.js and lib/url.js. Host mapping uses Python's
// `unicodedata` NFKC plus lower-casing for UTS #46 and `internal:punycode`.
// Blob object URLs (`URL.createObjectURL`) are absent: x2 has no `Blob`.
//
// Copyright (c) Sebastian Mayr
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

import * as sys from "py:sys";
import * as codec from "internal:buffer";
import { codedError, invalidArgType, invalidArgValue, missingArgs } from "internal:errors";
import { toASCII, toUnicode } from "internal:punycode";
import { inspect } from "internal:util/inspect";
import { validateFunction, validateObject, kValidateObjectAllowObjects } from "internal:validators";
import { Buffer } from "node:buffer";
import { posix, win32 } from "node:path";
import type * as QueryString from "node:querystring";
import * as natives from "internal:modules";
import { lazyModule } from "internal:pyutil";
import { ObjectDefineProperty, SafeSetOf, StringPrototypeCodePointAt, SymbolFor } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const isWindows = sys.platform === "win32";

// Loaded on first use: only percent-decoding, legacy `url.parse` queries and IDNA need them.
let querystringModule: typeof QueryString.default | undefined;
const querystring = (): typeof QueryString.default => querystringModule ??= natives.builtin("node:querystring");
const unicodedata: () => Dynamic = lazyModule("unicodedata");

interface URLRecord {
	scheme: string;
	username: string;
	password: string;
	host: string | number | number[] | null;
	port: number | null;
	path: string | string[];
	query: string | null;
	fragment: string | null;
}
interface ParseOptions {
	baseURL?: URLRecord | null;
	encodingOverride?: string;
	url?: URLRecord;
	stateOverride?: string;
}
function utf8Encode(value: string): Uint8Array {
	return codec.encodeUtf8(value);
}
function utf8DecodeWithoutBOM(value: Uint8Array): string {
	return codec.decodeUtf8(value, 0, value.length);
}

const infra = (() => {
	// Note that we take code points as JS numbers, not JS strings.

	function isASCIIDigit(c) {
		return c >= 0x30 && c <= 0x39;
	}

	function isASCIIAlpha(c) {
		return (c >= 0x41 && c <= 0x5a) || (c >= 0x61 && c <= 0x7a);
	}

	function isASCIIAlphanumeric(c) {
		return isASCIIAlpha(c) || isASCIIDigit(c);
	}

	function isASCIIHex(c) {
		return isASCIIDigit(c) || (c >= 0x41 && c <= 0x46) || (c >= 0x61 && c <= 0x66);
	}

	return {
		isASCIIDigit,
		isASCIIAlpha,
		isASCIIAlphanumeric,
		isASCIIHex,
	};
})();
const percent = (() => {
	const { isASCIIHex } = infra;

	function p(char) {
		return char.codePointAt(0);
	}

	/** `p` for the tables built while the module loads: the realm's own `codePointAt`. */
	function cp(char) {
		return StringPrototypeCodePointAt(char, 0);
	}

	// https://url.spec.whatwg.org/#percent-encode
	function percentEncode(c) {
		let hex = c.toString(16).toUpperCase();
		if (hex.length === 1) {
			hex = `0${hex}`;
		}

		return `%${hex}`;
	}

	// https://url.spec.whatwg.org/#percent-decode
	function percentDecodeBytes(input) {
		const output = new Uint8Array(input.byteLength);
		let outputIndex = 0;
		for (let i = 0; i < input.byteLength; ++i) {
			const byte = input[i];
			if (byte !== 0x25) {
				output[outputIndex++] = byte;
			} else if (byte === 0x25 && (!isASCIIHex(input[i + 1]) || !isASCIIHex(input[i + 2]))) {
				output[outputIndex++] = byte;
			} else {
				const bytePoint = parseInt(String.fromCodePoint(input[i + 1], input[i + 2]), 16);
				output[outputIndex++] = bytePoint;
				i += 2;
			}
		}

		return output.slice(0, outputIndex);
	}

	// https://url.spec.whatwg.org/#string-percent-decode
	function percentDecodeString(input) {
		const bytes = utf8Encode(input);
		return percentDecodeBytes(bytes);
	}

	// https://url.spec.whatwg.org/#c0-control-percent-encode-set
	function isC0ControlPercentEncode(c) {
		return c <= 0x1f || c > 0x7e;
	}

	// https://url.spec.whatwg.org/#fragment-percent-encode-set
	const extraFragmentPercentEncodeSet = SafeSetOf([cp(" "), cp('"'), cp("<"), cp(">"), cp("`")]);
	function isFragmentPercentEncode(c) {
		return isC0ControlPercentEncode(c) || extraFragmentPercentEncodeSet.has(c);
	}

	// https://url.spec.whatwg.org/#query-percent-encode-set
	const extraQueryPercentEncodeSet = SafeSetOf([cp(" "), cp('"'), cp("#"), cp("<"), cp(">")]);
	function isQueryPercentEncode(c) {
		return isC0ControlPercentEncode(c) || extraQueryPercentEncodeSet.has(c);
	}

	// https://url.spec.whatwg.org/#special-query-percent-encode-set
	function isSpecialQueryPercentEncode(c) {
		return isQueryPercentEncode(c) || c === p("'");
	}

	// https://url.spec.whatwg.org/#path-percent-encode-set
	const extraPathPercentEncodeSet = SafeSetOf([cp("?"), cp("`"), cp("{"), cp("}"), cp("^")]);
	function isPathPercentEncode(c) {
		return isQueryPercentEncode(c) || extraPathPercentEncodeSet.has(c);
	}

	// https://url.spec.whatwg.org/#userinfo-percent-encode-set
	const extraUserinfoPercentEncodeSet = SafeSetOf([
		cp("/"),
		cp(":"),
		cp(";"),
		cp("="),
		cp("@"),
		cp("["),
		cp("\\"),
		cp("]"),
		cp("|"),
	]);
	function isUserinfoPercentEncode(c) {
		return isPathPercentEncode(c) || extraUserinfoPercentEncodeSet.has(c);
	}

	// https://url.spec.whatwg.org/#component-percent-encode-set
	const extraComponentPercentEncodeSet = SafeSetOf([cp("$"), cp("%"), cp("&"), cp("+"), cp(",")]);
	function isComponentPercentEncode(c) {
		return isUserinfoPercentEncode(c) || extraComponentPercentEncodeSet.has(c);
	}

	// https://url.spec.whatwg.org/#application-x-www-form-urlencoded-percent-encode-set
	const extraURLEncodedPercentEncodeSet = SafeSetOf([cp("!"), cp("'"), cp("("), cp(")"), cp("~")]);
	function isURLEncodedPercentEncode(c) {
		return isComponentPercentEncode(c) || extraURLEncodedPercentEncodeSet.has(c);
	}

	// https://url.spec.whatwg.org/#code-point-percent-encode-after-encoding
	// https://url.spec.whatwg.org/#utf-8-percent-encode
	// The "-Internal" variant here has code points as JS strings. The external version used by other files has code points
	// as JS numbers, like the rest of the codebase.
	function utf8PercentEncodeCodePointInternal(codePoint, percentEncodePredicate) {
		// An ASCII code point is its own single UTF-8 byte.
		if (codePoint.length === 1 && codePoint.charCodeAt(0) < 0x80) {
			const byte = codePoint.charCodeAt(0);
			return percentEncodePredicate(byte) ? percentEncode(byte) : codePoint;
		}
		const bytes = utf8Encode(codePoint);
		let output = "";
		for (const byte of bytes) {
			// Our percentEncodePredicate operates on bytes, not code points, so this is slightly different from the spec.
			if (!percentEncodePredicate(byte)) {
				output += String.fromCharCode(byte);
			} else {
				output += percentEncode(byte);
			}
		}

		return output;
	}

	function utf8PercentEncodeCodePoint(codePoint, percentEncodePredicate) {
		return utf8PercentEncodeCodePointInternal(String.fromCodePoint(codePoint), percentEncodePredicate);
	}

	// https://url.spec.whatwg.org/#string-percent-encode-after-encoding
	// https://url.spec.whatwg.org/#string-utf-8-percent-encode
	function utf8PercentEncodeString(input, percentEncodePredicate, spaceAsPlus = false) {
		let output = "";
		for (const codePoint of input) {
			if (spaceAsPlus && codePoint === " ") {
				output += "+";
			} else {
				output += utf8PercentEncodeCodePointInternal(codePoint, percentEncodePredicate);
			}
		}
		return output;
	}

	return {
		isC0ControlPercentEncode,
		isFragmentPercentEncode,
		isQueryPercentEncode,
		isSpecialQueryPercentEncode,
		isPathPercentEncode,
		isUserinfoPercentEncode,
		isURLEncodedPercentEncode,
		percentDecodeString,
		percentDecodeBytes,
		utf8PercentEncodeString,
		utf8PercentEncodeCodePoint,
	};
})();
const parser = (() => {
	const parser = {} as {
		serializeURL(url: URLRecord, excludeFragment?: boolean): string;
		serializePath(url: URLRecord): string;
		serializeURLOrigin(url: URLRecord): string;
		basicURLParse(input: string, options?: ParseOptions): URLRecord | null;
		setTheUsername(url: URLRecord, name: string): void;
		setThePassword(url: URLRecord, password: string): void;
		serializeHost(host: URLRecord["host"]): string;
		cannotHaveAUsernamePasswordPort(url: URLRecord): boolean;
		hasAnOpaquePath(url: URLRecord): boolean;
		serializeInteger(value: number): string;
		domainToASCII(domain: string): string;
	};

	const {
		percentDecodeString,
		utf8PercentEncodeCodePoint,
		utf8PercentEncodeString,
		isC0ControlPercentEncode,
		isFragmentPercentEncode,
		isQueryPercentEncode,
		isSpecialQueryPercentEncode,
		isPathPercentEncode,
		isUserinfoPercentEncode,
	} = percent;

	function p(char) {
		return char.codePointAt(0);
	}

	/** `p` for the tables built while the module loads: the realm's own `codePointAt`. */
	function cp(char) {
		return StringPrototypeCodePointAt(char, 0);
	}

	const specialSchemes = {
		ftp: 21,
		file: null,
		http: 80,
		https: 443,
		ws: 80,
		wss: 443,
	};

	const failure = Symbol("failure");

	function countSymbols(str) {
		return [...str].length;
	}

	function at(input, idx) {
		const c = input[idx];
		return isNaN(c) ? undefined : String.fromCodePoint(c);
	}

	function isSingleDot(buffer) {
		return buffer === "." || buffer.toLowerCase() === "%2e";
	}

	function isDoubleDot(buffer) {
		buffer = buffer.toLowerCase();
		return buffer === ".." || buffer === "%2e." || buffer === ".%2e" || buffer === "%2e%2e";
	}

	function isWindowsDriveLetterCodePoints(cp1, cp2) {
		return infra.isASCIIAlpha(cp1) && (cp2 === p(":") || cp2 === p("|"));
	}

	function isWindowsDriveLetterString(string) {
		return string.length === 2 && infra.isASCIIAlpha(string.codePointAt(0)) && (string[1] === ":" || string[1] === "|");
	}

	function isNormalizedWindowsDriveLetterString(string) {
		return string.length === 2 && infra.isASCIIAlpha(string.codePointAt(0)) && string[1] === ":";
	}

	function containsForbiddenHostCodePoint(string) {
		return string.search(/\u0000|\u0009|\u000A|\u000D|\u0020|#|\/|:|<|>|\?|@|\[|\\|\]|\^|\|/u) !== -1;
	}

	function containsForbiddenDomainCodePoint(string) {
		return containsForbiddenHostCodePoint(string) || string.search(/[\u0000-\u001F]|%|\u007F/u) !== -1;
	}

	function isSpecialScheme(scheme: string): boolean {
		return Object.prototype.hasOwnProperty.call(specialSchemes, scheme);
	}

	function isSpecial(url) {
		return isSpecialScheme(url.scheme);
	}

	function isNotSpecial(url) {
		return !isSpecialScheme(url.scheme);
	}

	function defaultPort(scheme) {
		return specialSchemes[scheme];
	}

	function parseIPv4Number(input) {
		if (input === "") {
			return failure;
		}

		let R = 10;

		if (input.length >= 2 && input.charAt(0) === "0" && input.charAt(1).toLowerCase() === "x") {
			input = input.substring(2);
			R = 16;
		} else if (input.length >= 2 && input.charAt(0) === "0") {
			input = input.substring(1);
			R = 8;
		}

		if (input === "") {
			return 0;
		}

		let regex = /[^0-7]/u;
		if (R === 10) {
			regex = /[^0-9]/u;
		}
		if (R === 16) {
			regex = /[^0-9A-Fa-f]/u;
		}

		if (regex.test(input)) {
			return failure;
		}

		return parseInt(input, R);
	}

	function parseIPv4(input) {
		const parts = input.split(".");
		if (parts[parts.length - 1] === "") {
			if (parts.length > 1) {
				parts.pop();
			}
		}

		if (parts.length > 4) {
			return failure;
		}

		const numbers = [];
		for (const part of parts) {
			const n = parseIPv4Number(part);
			if (n === failure) {
				return failure;
			}

			numbers.push(n);
		}

		for (let i = 0; i < numbers.length - 1; ++i) {
			if (numbers[i] > 255) {
				return failure;
			}
		}
		if (numbers[numbers.length - 1] >= 256 ** (5 - numbers.length)) {
			return failure;
		}

		let ipv4 = numbers.pop();
		let counter = 0;

		for (const n of numbers) {
			ipv4 += n * 256 ** (3 - counter);
			++counter;
		}

		return ipv4;
	}

	function serializeIPv4(address) {
		let output = "";
		let n = address;

		for (let i = 1; i <= 4; ++i) {
			output = String(n % 256) + output;
			if (i !== 4) {
				output = `.${output}`;
			}
			n = Math.floor(n / 256);
		}

		return output;
	}

	function parseIPv6(input) {
		const address = [0, 0, 0, 0, 0, 0, 0, 0];
		let pieceIndex = 0;
		let compress = null;
		let pointer = 0;

		input = Array.from(input, (c) => c.codePointAt(0));

		if (input[pointer] === p(":")) {
			if (input[pointer + 1] !== p(":")) {
				return failure;
			}

			pointer += 2;
			++pieceIndex;
			compress = pieceIndex;
		}

		while (pointer < input.length) {
			if (pieceIndex === 8) {
				return failure;
			}

			if (input[pointer] === p(":")) {
				if (compress !== null) {
					return failure;
				}
				++pointer;
				++pieceIndex;
				compress = pieceIndex;
				continue;
			}

			let value = 0;
			let length = 0;

			while (length < 4 && infra.isASCIIHex(input[pointer])) {
				value = value * 0x10 + parseInt(at(input, pointer), 16);
				++pointer;
				++length;
			}

			if (input[pointer] === p(".")) {
				if (length === 0) {
					return failure;
				}

				pointer -= length;

				if (pieceIndex > 6) {
					return failure;
				}

				let numbersSeen = 0;

				while (input[pointer] !== undefined) {
					let ipv4Piece = null;

					if (numbersSeen > 0) {
						if (input[pointer] === p(".") && numbersSeen < 4) {
							++pointer;
						} else {
							return failure;
						}
					}

					if (!infra.isASCIIDigit(input[pointer])) {
						return failure;
					}

					while (infra.isASCIIDigit(input[pointer])) {
						const number = parseInt(at(input, pointer));
						if (ipv4Piece === null) {
							ipv4Piece = number;
						} else if (ipv4Piece === 0) {
							return failure;
						} else {
							ipv4Piece = ipv4Piece * 10 + number;
						}
						if (ipv4Piece > 255) {
							return failure;
						}
						++pointer;
					}

					address[pieceIndex] = address[pieceIndex] * 0x100 + ipv4Piece;

					++numbersSeen;

					if (numbersSeen === 2 || numbersSeen === 4) {
						++pieceIndex;
					}
				}

				if (numbersSeen !== 4) {
					return failure;
				}

				break;
			} else if (input[pointer] === p(":")) {
				++pointer;
				if (input[pointer] === undefined) {
					return failure;
				}
			} else if (input[pointer] !== undefined) {
				return failure;
			}

			address[pieceIndex] = value;
			++pieceIndex;
		}

		if (compress !== null) {
			let swaps = pieceIndex - compress;
			pieceIndex = 7;
			while (pieceIndex !== 0 && swaps > 0) {
				const temp = address[compress + swaps - 1];
				address[compress + swaps - 1] = address[pieceIndex];
				address[pieceIndex] = temp;
				--pieceIndex;
				--swaps;
			}
		} else if (compress === null && pieceIndex !== 8) {
			return failure;
		}

		return address;
	}

	function serializeIPv6(address) {
		let output = "";
		const compress = findTheIPv6AddressCompressedPieceIndex(address);
		let ignore0 = false;

		for (let pieceIndex = 0; pieceIndex <= 7; ++pieceIndex) {
			if (ignore0 && address[pieceIndex] === 0) {
				continue;
			} else if (ignore0) {
				ignore0 = false;
			}

			if (compress === pieceIndex) {
				const separator = pieceIndex === 0 ? "::" : ":";
				output += separator;
				ignore0 = true;
				continue;
			}

			output += address[pieceIndex].toString(16);

			if (pieceIndex !== 7) {
				output += ":";
			}
		}

		return output;
	}

	function parseHost(input, isOpaque = false) {
		if (input[0] === "[") {
			if (input[input.length - 1] !== "]") {
				return failure;
			}

			return parseIPv6(input.substring(1, input.length - 1));
		}

		if (isOpaque) {
			return parseOpaqueHost(input);
		}

		const domain = utf8DecodeWithoutBOM(percentDecodeString(input));
		const asciiDomain = domainToASCII(domain);
		if (asciiDomain === failure) {
			return failure;
		}

		if (endsInANumber(asciiDomain)) {
			return parseIPv4(asciiDomain);
		}

		return asciiDomain;
	}

	function endsInANumber(input) {
		const parts = input.split(".");
		if (parts[parts.length - 1] === "") {
			if (parts.length === 1) {
				return false;
			}
			parts.pop();
		}

		const last = parts[parts.length - 1];
		if (parseIPv4Number(last) !== failure) {
			return true;
		}

		if (/^[0-9]+$/u.test(last)) {
			return true;
		}

		return false;
	}

	function parseOpaqueHost(input) {
		if (containsForbiddenHostCodePoint(input)) {
			return failure;
		}

		return utf8PercentEncodeString(input, isC0ControlPercentEncode);
	}

	function findTheIPv6AddressCompressedPieceIndex(address) {
		let longestIndex = null;
		let longestSize = 1; // only find elements > 1
		let foundIndex = null;
		let foundSize = 0;

		for (let pieceIndex = 0; pieceIndex < address.length; ++pieceIndex) {
			if (address[pieceIndex] !== 0) {
				if (foundSize > longestSize) {
					longestIndex = foundIndex;
					longestSize = foundSize;
				}

				foundIndex = null;
				foundSize = 0;
			} else {
				if (foundIndex === null) {
					foundIndex = pieceIndex;
				}
				++foundSize;
			}
		}

		if (foundSize > longestSize) {
			return foundIndex;
		}

		return longestIndex;
	}

	function serializeHost(host) {
		if (typeof host === "string") return host;
		if (typeof host === "number") {
			return serializeIPv4(host);
		}

		// IPv6 serializer
		if (host instanceof Array) {
			return `[${serializeIPv6(host)}]`;
		}

		return host;
	}

	/** UTS #46 mapping approximated by NFKC plus lower-casing (nontransitional: `ß` and ZWJ/ZWNJ are kept). */
	function mapDomain(domain: string): string {
		return String(unicodedata().normalize("NFKC", domain))
			.toLowerCase()
			.replace(/[\u3002\uFF0E\uFF61]/g, ".");
	}

	const disallowedDomainCodePoint = /[\u0000-\u0020\u007F-\u009F\uD800-\uDFFF]/u;

	function domainToASCII(domain: string): string | typeof failure {
		const mapped = mapDomain(domain);
		if (disallowedDomainCodePoint.test(mapped)) return failure;
		for (const label of mapped.split(".")) {
			// An `xn--` label is already Punycode: it must stay ASCII.
			if (label.startsWith("xn--") && /[^\0-\x7F]/.test(label)) return failure;
		}
		let result: string;
		try {
			result = toASCII(mapped).toLowerCase();
		} catch (error) {
			// Punycode reports labels it cannot encode as RangeError.
			if (error instanceof RangeError) return failure;
			throw error;
		}
		if (!result || containsForbiddenDomainCodePoint(result)) return failure;
		for (const label of result.split(".")) {
			if (label.startsWith("xn--")) {
				let decoded: string;
				try {
					decoded = toUnicode(label);
				} catch (error) {
					if (error instanceof RangeError) return failure;
					throw error;
				}
				// A Punycode label must decode to an already-mapped, valid non-ASCII label.
				if (
					decoded === label ||
					!/[^\0-\x7F]/.test(decoded) ||
					disallowedDomainCodePoint.test(decoded) ||
					mapDomain(decoded) !== decoded ||
					toASCII(decoded).toLowerCase() !== label
				) {
					return failure;
				}
			}
		}
		return result;
	}

	function trimControlChars(string) {
		// Avoid using regexp because of this V8 bug: https://issues.chromium.org/issues/42204424

		let start = 0;
		let end = string.length;
		for (; start < end; ++start) {
			if (string.charCodeAt(start) > 0x20) {
				break;
			}
		}
		for (; end > start; --end) {
			if (string.charCodeAt(end - 1) > 0x20) {
				break;
			}
		}
		return string.substring(start, end);
	}

	function trimTabAndNewline(url) {
		return url.replace(/\u0009|\u000A|\u000D/gu, "");
	}

	function shortenPath(url) {
		const { path } = url;
		if (path.length === 0) {
			return;
		}
		if (url.scheme === "file" && path.length === 1 && isNormalizedWindowsDriveLetter(path[0])) {
			return;
		}

		path.pop();
	}

	function includesCredentials(url) {
		return url.username !== "" || url.password !== "";
	}

	function cannotHaveAUsernamePasswordPort(url) {
		return url.host === null || url.host === "" || url.scheme === "file";
	}

	function hasAnOpaquePath(url) {
		return typeof url.path === "string";
	}

	function isNormalizedWindowsDriveLetter(string) {
		return /^[A-Za-z]:$/u.test(string);
	}

	function URLStateMachine(input, base?, encodingOverride?, url?, stateOverride?) {
		this.pointer = 0;
		this.input = input;
		this.base = base || null;
		this.encodingOverride = encodingOverride || "utf-8";
		this.stateOverride = stateOverride;
		this.url = url;
		this.failure = false;
		this.parseError = false;

		if (!this.url) {
			this.url = {
				scheme: "",
				username: "",
				password: "",
				host: null,
				port: null,
				path: [],
				query: null,
				fragment: null,
			};

			const res = trimControlChars(this.input);
			if (res !== this.input) {
				this.parseError = true;
			}
			this.input = res;
		}

		const res = trimTabAndNewline(this.input);
		if (res !== this.input) {
			this.parseError = true;
		}
		this.input = res;

		this.state = stateOverride || "scheme start";

		this.buffer = "";
		this.atFlag = false;
		this.arrFlag = false;
		this.passwordTokenSeenFlag = false;

		this.input = Array.from(this.input, (c) => c.codePointAt(0));

		for (; this.pointer <= this.input.length; ++this.pointer) {
			const c = this.input[this.pointer];
			const cStr = isNaN(c) ? undefined : String.fromCodePoint(c);

			// exec state machine
			const ret = stateHandler(this.state).call(this, c, cStr);
			if (!ret) {
				break; // terminate algorithm
			} else if (ret === failure) {
				this.failure = true;
				break;
			}
		}
	}

	// The `parse <state>` method of the prototype, without building its name per code point.
	const stateHandlers = new Map<string, Function>();
	function stateHandler(state: string): Function {
		let handler = stateHandlers.get(state);
		if (handler === undefined) {
			handler = URLStateMachine.prototype[`parse ${state}`];
			stateHandlers.set(state, handler);
		}
		return handler;
	}

	URLStateMachine.prototype["parse scheme start"] = function parseSchemeStart(c, cStr) {
		if (infra.isASCIIAlpha(c)) {
			this.buffer += cStr.toLowerCase();
			this.state = "scheme";
		} else if (!this.stateOverride) {
			this.state = "no scheme";
			--this.pointer;
		} else {
			this.parseError = true;
			return failure;
		}

		return true;
	};

	URLStateMachine.prototype["parse scheme"] = function parseScheme(c, cStr) {
		if (infra.isASCIIAlphanumeric(c) || c === p("+") || c === p("-") || c === p(".")) {
			this.buffer += cStr.toLowerCase();
		} else if (c === p(":")) {
			if (this.stateOverride) {
				if (isSpecial(this.url) && !isSpecialScheme(this.buffer)) {
					return false;
				}

				if (!isSpecial(this.url) && isSpecialScheme(this.buffer)) {
					return false;
				}

				if ((includesCredentials(this.url) || this.url.port !== null) && this.buffer === "file") {
					return false;
				}

				if (this.url.scheme === "file" && this.url.host === "") {
					return false;
				}
			}
			this.url.scheme = this.buffer;
			if (this.stateOverride) {
				if (this.url.port === defaultPort(this.url.scheme)) {
					this.url.port = null;
				}
				return false;
			}
			this.buffer = "";
			if (this.url.scheme === "file") {
				if (this.input[this.pointer + 1] !== p("/") || this.input[this.pointer + 2] !== p("/")) {
					this.parseError = true;
				}
				this.state = "file";
			} else if (isSpecial(this.url) && this.base !== null && this.base.scheme === this.url.scheme) {
				this.state = "special relative or authority";
			} else if (isSpecial(this.url)) {
				this.state = "special authority slashes";
			} else if (this.input[this.pointer + 1] === p("/")) {
				this.state = "path or authority";
				++this.pointer;
			} else {
				this.url.path = "";
				this.state = "opaque path";
			}
		} else if (!this.stateOverride) {
			this.buffer = "";
			this.state = "no scheme";
			this.pointer = -1;
		} else {
			this.parseError = true;
			return failure;
		}

		return true;
	};

	URLStateMachine.prototype["parse no scheme"] = function parseNoScheme(c) {
		if (this.base === null || (hasAnOpaquePath(this.base) && c !== p("#"))) {
			return failure;
		} else if (hasAnOpaquePath(this.base) && c === p("#")) {
			this.url.scheme = this.base.scheme;
			this.url.path = this.base.path;
			this.url.query = this.base.query;
			this.url.fragment = "";
			this.state = "fragment";
		} else if (this.base.scheme === "file") {
			this.state = "file";
			--this.pointer;
		} else {
			this.state = "relative";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse special relative or authority"] = function parseSpecialRelativeOrAuthority(c) {
		if (c === p("/") && this.input[this.pointer + 1] === p("/")) {
			this.state = "special authority ignore slashes";
			++this.pointer;
		} else {
			this.parseError = true;
			this.state = "relative";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse path or authority"] = function parsePathOrAuthority(c) {
		if (c === p("/")) {
			this.state = "authority";
		} else {
			this.state = "path";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse relative"] = function parseRelative(c) {
		this.url.scheme = this.base.scheme;
		if (c === p("/")) {
			this.state = "relative slash";
		} else if (isSpecial(this.url) && c === p("\\")) {
			this.parseError = true;
			this.state = "relative slash";
		} else {
			this.url.username = this.base.username;
			this.url.password = this.base.password;
			this.url.host = this.base.host;
			this.url.port = this.base.port;
			this.url.path = this.base.path.slice();
			this.url.query = this.base.query;
			if (c === p("?")) {
				this.url.query = "";
				this.state = "query";
			} else if (c === p("#")) {
				this.url.fragment = "";
				this.state = "fragment";
			} else if (!isNaN(c)) {
				this.url.query = null;
				this.url.path.pop();
				this.state = "path";
				--this.pointer;
			}
		}

		return true;
	};

	URLStateMachine.prototype["parse relative slash"] = function parseRelativeSlash(c) {
		if (isSpecial(this.url) && (c === p("/") || c === p("\\"))) {
			if (c === p("\\")) {
				this.parseError = true;
			}
			this.state = "special authority ignore slashes";
		} else if (c === p("/")) {
			this.state = "authority";
		} else {
			this.url.username = this.base.username;
			this.url.password = this.base.password;
			this.url.host = this.base.host;
			this.url.port = this.base.port;
			this.state = "path";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse special authority slashes"] = function parseSpecialAuthoritySlashes(c) {
		if (c === p("/") && this.input[this.pointer + 1] === p("/")) {
			this.state = "special authority ignore slashes";
			++this.pointer;
		} else {
			this.parseError = true;
			this.state = "special authority ignore slashes";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse special authority ignore slashes"] = function parseSpecialAuthorityIgnoreSlashes(c) {
		if (c !== p("/") && c !== p("\\")) {
			this.state = "authority";
			--this.pointer;
		} else {
			this.parseError = true;
		}

		return true;
	};

	URLStateMachine.prototype["parse authority"] = function parseAuthority(c, cStr) {
		if (c === p("@")) {
			this.parseError = true;
			if (this.atFlag) {
				this.buffer = `%40${this.buffer}`;
			}
			this.atFlag = true;

			// careful, this is based on buffer and has its own pointer (this.pointer != pointer) and inner chars
			const codePoints = Array.from(this.buffer);
			const len = codePoints.length;
			for (let pointer = 0; pointer < len; ++pointer) {
				const codePoint = codePoints[pointer].codePointAt(0);

				if (codePoint === p(":") && !this.passwordTokenSeenFlag) {
					this.passwordTokenSeenFlag = true;
					continue;
				}
				const encodedCodePoints = utf8PercentEncodeCodePoint(codePoint, isUserinfoPercentEncode);
				if (this.passwordTokenSeenFlag) {
					this.url.password += encodedCodePoints;
				} else {
					this.url.username += encodedCodePoints;
				}
			}
			this.buffer = "";
		} else if (isNaN(c) || c === p("/") || c === p("?") || c === p("#") || (isSpecial(this.url) && c === p("\\"))) {
			if (this.atFlag && this.buffer === "") {
				this.parseError = true;
				return failure;
			}
			this.pointer -= countSymbols(this.buffer) + 1;
			this.buffer = "";
			this.state = "host";
		} else {
			this.buffer += cStr;
		}

		return true;
	};

	URLStateMachine.prototype["parse hostname"] = URLStateMachine.prototype["parse host"] = function parseHostName(
		c,
		cStr,
	) {
		if (this.stateOverride && this.url.scheme === "file") {
			--this.pointer;
			this.state = "file host";
		} else if (c === p(":") && !this.arrFlag) {
			if (this.buffer === "") {
				this.parseError = true;
				return failure;
			}

			if (this.stateOverride === "hostname") {
				return false;
			}

			const host = parseHost(this.buffer, isNotSpecial(this.url));
			if (host === failure) {
				return failure;
			}

			this.url.host = host;
			this.buffer = "";
			this.state = "port";
		} else if (isNaN(c) || c === p("/") || c === p("?") || c === p("#") || (isSpecial(this.url) && c === p("\\"))) {
			--this.pointer;
			if (isSpecial(this.url) && this.buffer === "") {
				this.parseError = true;
				return failure;
			} else if (
				this.stateOverride &&
				this.buffer === "" &&
				(includesCredentials(this.url) || this.url.port !== null)
			) {
				this.parseError = true;
				return false;
			}

			const host = parseHost(this.buffer, isNotSpecial(this.url));
			if (host === failure) {
				return failure;
			}

			this.url.host = host;
			this.buffer = "";
			this.state = "path start";
			if (this.stateOverride) {
				return false;
			}
		} else {
			if (c === p("[")) {
				this.arrFlag = true;
			} else if (c === p("]")) {
				this.arrFlag = false;
			}
			this.buffer += cStr;
		}

		return true;
	};

	URLStateMachine.prototype["parse port"] = function parsePort(c, cStr) {
		if (infra.isASCIIDigit(c)) {
			this.buffer += cStr;
		} else if (
			isNaN(c) ||
			c === p("/") ||
			c === p("?") ||
			c === p("#") ||
			(isSpecial(this.url) && c === p("\\")) ||
			this.stateOverride
		) {
			if (this.buffer !== "") {
				const port = parseInt(this.buffer);
				if (port > 2 ** 16 - 1) {
					this.parseError = true;
					return failure;
				}
				this.url.port = port === defaultPort(this.url.scheme) ? null : port;
				this.buffer = "";
			}
			if (this.stateOverride) {
				return false;
			}
			this.state = "path start";
			--this.pointer;
		} else {
			this.parseError = true;
			return failure;
		}

		return true;
	};

	const fileOtherwiseCodePoints = SafeSetOf([cp("/"), cp("\\"), cp("?"), cp("#")]);

	function startsWithWindowsDriveLetter(input, pointer) {
		const length = input.length - pointer;
		return (
			length >= 2 &&
			isWindowsDriveLetterCodePoints(input[pointer], input[pointer + 1]) &&
			(length === 2 || fileOtherwiseCodePoints.has(input[pointer + 2]))
		);
	}

	URLStateMachine.prototype["parse file"] = function parseFile(c) {
		this.url.scheme = "file";
		this.url.host = "";

		if (c === p("/") || c === p("\\")) {
			if (c === p("\\")) {
				this.parseError = true;
			}
			this.state = "file slash";
		} else if (this.base !== null && this.base.scheme === "file") {
			this.url.host = this.base.host;
			this.url.path = this.base.path.slice();
			this.url.query = this.base.query;
			if (c === p("?")) {
				this.url.query = "";
				this.state = "query";
			} else if (c === p("#")) {
				this.url.fragment = "";
				this.state = "fragment";
			} else if (!isNaN(c)) {
				this.url.query = null;
				if (!startsWithWindowsDriveLetter(this.input, this.pointer)) {
					shortenPath(this.url);
				} else {
					this.parseError = true;
					this.url.path = [];
				}

				this.state = "path";
				--this.pointer;
			}
		} else {
			this.state = "path";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse file slash"] = function parseFileSlash(c) {
		if (c === p("/") || c === p("\\")) {
			if (c === p("\\")) {
				this.parseError = true;
			}
			this.state = "file host";
		} else {
			if (this.base !== null && this.base.scheme === "file") {
				if (
					!startsWithWindowsDriveLetter(this.input, this.pointer) &&
					isNormalizedWindowsDriveLetterString(this.base.path[0])
				) {
					this.url.path.push(this.base.path[0]);
				}
				this.url.host = this.base.host;
			}
			this.state = "path";
			--this.pointer;
		}

		return true;
	};

	URLStateMachine.prototype["parse file host"] = function parseFileHost(c, cStr) {
		if (isNaN(c) || c === p("/") || c === p("\\") || c === p("?") || c === p("#")) {
			--this.pointer;
			if (!this.stateOverride && isWindowsDriveLetterString(this.buffer)) {
				this.parseError = true;
				this.state = "path";
			} else if (this.buffer === "") {
				this.url.host = "";
				if (this.stateOverride) {
					return false;
				}
				this.state = "path start";
			} else {
				let host = parseHost(this.buffer, isNotSpecial(this.url));
				if (host === failure) {
					return failure;
				}
				if (host === "localhost") {
					host = "";
				}
				this.url.host = host;

				if (this.stateOverride) {
					return false;
				}

				this.buffer = "";
				this.state = "path start";
			}
		} else {
			this.buffer += cStr;
		}

		return true;
	};

	URLStateMachine.prototype["parse path start"] = function parsePathStart(c) {
		if (isSpecial(this.url)) {
			if (c === p("\\")) {
				this.parseError = true;
			}
			this.state = "path";

			if (c !== p("/") && c !== p("\\")) {
				--this.pointer;
			}
		} else if (!this.stateOverride && c === p("?")) {
			this.url.query = "";
			this.state = "query";
		} else if (!this.stateOverride && c === p("#")) {
			this.url.fragment = "";
			this.state = "fragment";
		} else if (c !== undefined) {
			this.state = "path";
			if (c !== p("/")) {
				--this.pointer;
			}
		} else if (this.stateOverride && this.url.host === null) {
			this.url.path.push("");
		}

		return true;
	};

	URLStateMachine.prototype["parse path"] = function parsePath(c) {
		if (
			isNaN(c) ||
			c === p("/") ||
			(isSpecial(this.url) && c === p("\\")) ||
			(!this.stateOverride && (c === p("?") || c === p("#")))
		) {
			if (isSpecial(this.url) && c === p("\\")) {
				this.parseError = true;
			}

			if (isDoubleDot(this.buffer)) {
				shortenPath(this.url);
				if (c !== p("/") && !(isSpecial(this.url) && c === p("\\"))) {
					this.url.path.push("");
				}
			} else if (isSingleDot(this.buffer) && c !== p("/") && !(isSpecial(this.url) && c === p("\\"))) {
				this.url.path.push("");
			} else if (!isSingleDot(this.buffer)) {
				if (this.url.scheme === "file" && this.url.path.length === 0 && isWindowsDriveLetterString(this.buffer)) {
					this.buffer = `${this.buffer[0]}:`;
				}
				this.url.path.push(this.buffer);
			}
			this.buffer = "";
			if (c === p("?")) {
				this.url.query = "";
				this.state = "query";
			}
			if (c === p("#")) {
				this.url.fragment = "";
				this.state = "fragment";
			}
		} else {
			if (
				c === p("%") &&
				(!infra.isASCIIHex(this.input[this.pointer + 1]) || !infra.isASCIIHex(this.input[this.pointer + 2]))
			) {
				this.parseError = true;
			}

			this.buffer += utf8PercentEncodeCodePoint(c, isPathPercentEncode);
		}

		return true;
	};

	URLStateMachine.prototype["parse opaque path"] = function parseOpaquePath(c) {
		if (c === p("?")) {
			this.url.query = "";
			this.state = "query";
		} else if (c === p("#")) {
			this.url.fragment = "";
			this.state = "fragment";
		} else if (c === p(" ")) {
			const remaining = this.input[this.pointer + 1];
			if (remaining === p("?") || remaining === p("#")) {
				this.url.path += "%20";
			} else {
				this.url.path += " ";
			}
		} else {
			if (!isNaN(c) && c !== p("%")) {
				this.parseError = true;
			}

			if (
				c === p("%") &&
				(!infra.isASCIIHex(this.input[this.pointer + 1]) || !infra.isASCIIHex(this.input[this.pointer + 2]))
			) {
				this.parseError = true;
			}

			if (!isNaN(c)) {
				this.url.path += utf8PercentEncodeCodePoint(c, isC0ControlPercentEncode);
			}
		}

		return true;
	};

	URLStateMachine.prototype["parse query"] = function parseQuery(c, cStr) {
		if (!isSpecial(this.url) || this.url.scheme === "ws" || this.url.scheme === "wss") {
			this.encodingOverride = "utf-8";
		}

		if ((!this.stateOverride && c === p("#")) || isNaN(c)) {
			const queryPercentEncodePredicate = isSpecial(this.url) ? isSpecialQueryPercentEncode : isQueryPercentEncode;
			this.url.query += utf8PercentEncodeString(this.buffer, queryPercentEncodePredicate);

			this.buffer = "";

			if (c === p("#")) {
				this.url.fragment = "";
				this.state = "fragment";
			}
		} else if (!isNaN(c)) {
			if (
				c === p("%") &&
				(!infra.isASCIIHex(this.input[this.pointer + 1]) || !infra.isASCIIHex(this.input[this.pointer + 2]))
			) {
				this.parseError = true;
			}

			this.buffer += cStr;
		}

		return true;
	};

	URLStateMachine.prototype["parse fragment"] = function parseFragment(c) {
		if (!isNaN(c)) {
			if (
				c === p("%") &&
				(!infra.isASCIIHex(this.input[this.pointer + 1]) || !infra.isASCIIHex(this.input[this.pointer + 2]))
			) {
				this.parseError = true;
			}

			this.url.fragment += utf8PercentEncodeCodePoint(c, isFragmentPercentEncode);
		}

		return true;
	};

	function serializeURL(url, excludeFragment) {
		let output = `${url.scheme}:`;
		if (url.host !== null) {
			output += "//";

			if (url.username !== "" || url.password !== "") {
				output += url.username;
				if (url.password !== "") {
					output += `:${url.password}`;
				}
				output += "@";
			}

			output += serializeHost(url.host);

			if (url.port !== null) {
				output += `:${url.port}`;
			}
		}

		if (url.host === null && !hasAnOpaquePath(url) && url.path.length > 1 && url.path[0] === "") {
			output += "/.";
		}
		output += serializePath(url);

		if (url.query !== null) {
			output += `?${url.query}`;
		}

		if (!excludeFragment && url.fragment !== null) {
			output += `#${url.fragment}`;
		}

		return output;
	}

	function serializeOrigin(tuple) {
		let result = `${tuple.scheme}://`;
		result += serializeHost(tuple.host);

		if (tuple.port !== null) {
			result += `:${tuple.port}`;
		}

		return result;
	}

	function serializePath(url) {
		if (hasAnOpaquePath(url)) {
			return url.path;
		}

		let output = "";
		for (const segment of url.path) {
			output += `/${segment}`;
		}
		return output;
	}

	parser.serializeURL = serializeURL;

	parser.serializePath = serializePath;

	parser.serializeURLOrigin = function (url) {
		// https://url.spec.whatwg.org/#concept-url-origin
		switch (url.scheme) {
			case "blob": {
				const pathURL = parser.basicURLParse(serializePath(url));
				if (pathURL === null) {
					return "null";
				}
				if (pathURL.scheme !== "http" && pathURL.scheme !== "https") {
					return "null";
				}
				return parser.serializeURLOrigin(pathURL);
			}
			case "ftp":
			case "http":
			case "https":
			case "ws":
			case "wss":
				return serializeOrigin({
					scheme: url.scheme,
					host: url.host,
					port: url.port,
				});
			case "file":
				// The spec says:
				// > Unfortunate as it is, this is left as an exercise to the reader. When in doubt, return a new opaque origin.
				// Browsers tested so far:
				// - Chrome says "file://", but treats file: URLs as cross-origin for most (all?) purposes; see e.g.
				//   https://bugs.chromium.org/p/chromium/issues/detail?id=37586
				// - Firefox says "null", but treats file: URLs as same-origin sometimes based on directory stuff; see
				//   https://developer.mozilla.org/en-US/docs/Archive/Misc_top_level/Same-origin_policy_for_file:_URIs
				return "null";
			default:
				// serializing an opaque origin returns "null"
				return "null";
		}
	};

	function parseSimpleHttpURL(input) {
		const len = input.length;
		let scheme;
		let defaultP;
		let pos;
		if (len > 7 && input.charCodeAt(0) === 0x68 && input.charCodeAt(1) === 0x74 && input.charCodeAt(2) === 0x74 && input.charCodeAt(3) === 0x70) {
			const c4 = input.charCodeAt(4);
			if (c4 === 0x3a && input.charCodeAt(5) === 0x2f && input.charCodeAt(6) === 0x2f) {
				scheme = "http";
				defaultP = 80;
				pos = 7;
			} else if (c4 === 0x73 && len > 8 && input.charCodeAt(5) === 0x3a && input.charCodeAt(6) === 0x2f && input.charCodeAt(7) === 0x2f) {
				scheme = "https";
				defaultP = 443;
				pos = 8;
			} else {
				return null;
			}
		} else {
			return null;
		}

		// Parse authority: simple ASCII hostname or canonical dotted-quad IPv4 (no userinfo, IPv6, punycode, percent).
		const hostStart = pos;
		let lastDot = pos - 1;
		let dotCount = 0;
		let seenAlphaInLabel = false;
		let seenAnyNonDigitOrDot = false;
		let seenX = false;
		while (pos < len) {
			const c = input.charCodeAt(pos);
			if (c === 0x3a || c === 0x2f || c === 0x3f || c === 0x23) break;
			if (c >= 0x61 && c <= 0x7a) {
				seenAlphaInLabel = true;
				seenAnyNonDigitOrDot = true;
				if (c === 0x78 && pos === lastDot + 2 && input.charCodeAt(pos - 1) === 0x30) seenX = true;
			} else if (c >= 0x30 && c <= 0x39) {
				// digits allowed
			} else if (c === 0x2d) {
				seenAnyNonDigitOrDot = true;
				// hyphen: bail out if leading/trailing or '--' (could be xn--)
				if (pos === lastDot + 1 || (pos > lastDot + 1 && input.charCodeAt(pos - 1) === 0x2d)) return null;
			} else if (c === 0x2e) {
				if (pos === hostStart || pos === lastDot + 1) return null;
				dotCount++;
				lastDot = pos;
				seenAlphaInLabel = false;
				seenX = false;
			} else {
				return null;
			}
			pos++;
		}
		if (pos === hostStart) return null;
		const hostEnd = pos;
		if (input.charCodeAt(hostEnd - 1) === 0x2e || input.charCodeAt(hostEnd - 1) === 0x2d) {
			return null;
		}
		let host;
		if (!seenAnyNonDigitOrDot && dotCount === 3) {
			// Canonical decimal dotted-quad IPv4 (reject leading zeros so octal IPv4 falls back).
			let ipv4 = 0;
			let octet = 0;
			let digits = 0;
			for (let i = hostStart; i <= hostEnd; i++) {
				if (i === hostEnd || input.charCodeAt(i) === 0x2e) {
					if (digits === 0 || octet > 255) return null;
					ipv4 = ipv4 * 256 + octet;
					octet = 0;
					digits = 0;
				} else {
					const d = input.charCodeAt(i) - 0x30;
					if (digits === 1 && octet === 0) return null;
					octet = octet * 10 + d;
					digits++;
					if (digits > 3) return null;
				}
			}
			host = ipv4;
		} else if (!seenAlphaInLabel || seenX) {
			// Numeric-ending or hex/octal host: let full WHATWG parser handle it.
			return null;
		} else {
			host = input.slice(hostStart, hostEnd);
		}

		let port = null;
		if (pos < len && input.charCodeAt(pos) === 0x3a) {
			pos++;
			const portStart = pos;
			let pVal = 0;
			while (pos < len) {
				const c = input.charCodeAt(pos);
				if (c >= 0x30 && c <= 0x39) {
					pVal = pVal * 10 + (c - 0x30);
					if (pVal > 65535) return null;
					pos++;
				} else if (c === 0x2f || c === 0x3f || c === 0x23) {
					break;
				} else {
					return null;
				}
			}
			if (pos > portStart && pVal !== defaultP) port = pVal;
		}

		const path = [];
		if (pos === len) {
			path.push("");
		} else if (input.charCodeAt(pos) === 0x2f) {
			pos++;
			let segStart = pos;
			while (pos < len) {
				const c = input.charCodeAt(pos);
				if (c === 0x2f) {
					const seg = input.slice(segStart, pos);
					if (seg === "." || seg === "..") return null;
					path.push(seg);
					segStart = pos + 1;
					pos++;
				} else if (c === 0x3f || c === 0x23) {
					break;
				} else if (
					(c >= 0x61 && c <= 0x7a) ||
					(c >= 0x41 && c <= 0x5a) ||
					(c >= 0x30 && c <= 0x39) ||
					c === 0x2d || c === 0x5f || c === 0x2e || c === 0x7e || c === 0x3a || c === 0x40 || c === 0x21 || c === 0x24 || c === 0x26 || c === 0x27 || c === 0x28 || c === 0x29 || c === 0x2a || c === 0x2b || c === 0x2c || c === 0x3b || c === 0x3d
				) {
					pos++;
				} else {
					return null;
				}
			}
			const lastSeg = input.slice(segStart, pos);
			if (lastSeg === "." || lastSeg === "..") return null;
			path.push(lastSeg);
		} else {
			path.push("");
		}

		let query = null;
		if (pos < len && input.charCodeAt(pos) === 0x3f) {
			pos++;
			const qStart = pos;
			while (pos < len) {
				const c = input.charCodeAt(pos);
				if (c === 0x23) break;
				if (c <= 0x20 || c >= 0x7f || c === 0x22 || c === 0x27 || c === 0x3c || c === 0x3e || c === 0x25) return null;
				pos++;
			}
			query = input.slice(qStart, pos);
		}

		let fragment = null;
		if (pos < len && input.charCodeAt(pos) === 0x23) {
			pos++;
			const fStart = pos;
			while (pos < len) {
				const c = input.charCodeAt(pos);
				if (c <= 0x20 || c >= 0x7f || c === 0x22 || c === 0x3c || c === 0x3e || c === 0x60 || c === 0x25) return null;
				pos++;
			}
			fragment = input.slice(fStart, pos);
		}

		return {
			scheme,
			username: "",
			password: "",
			host,
			port,
			path,
			query,
			fragment,
		};
	}

	// `file:///` and an absolute path of segments the path state copies unchanged: no
	// percent-encoding, `.`/`..` segment, backslash, Windows drive quirk, query or fragment.
	function parseSimpleFileURL(input) {
		const len = input.length;
		if (len < 8 || !input.startsWith("file:///")) return null;
		const path = [];
		let segStart = 8;
		for (let pos = 8; pos <= len; pos++) {
			const c = pos < len ? input.charCodeAt(pos) : 0x2f;
			if (c === 0x2f) {
				const seg = input.slice(segStart, pos);
				if (seg === "." || seg === "..") return null;
				path.push(seg);
				segStart = pos + 1;
			} else if (!(
				(c >= 0x61 && c <= 0x7a) ||
				(c >= 0x41 && c <= 0x5a) ||
				(c >= 0x30 && c <= 0x39) ||
				c === 0x2d || c === 0x5f || c === 0x2e || c === 0x7e || c === 0x3a || c === 0x40 || c === 0x21 || c === 0x24 || c === 0x26 || c === 0x27 || c === 0x28 || c === 0x29 || c === 0x2a || c === 0x2b || c === 0x2c || c === 0x3b || c === 0x3d
			)) {
				return null;
			}
		}
		return { scheme: "file", username: "", password: "", host: "", port: null, path, query: null, fragment: null };
	}

	// Cache only whole, base-independent parses. Limit key size as well as entry count
	// so a few very large URLs cannot remain live indefinitely.
	const parseCache = new Map<string, URLRecord | null>();
	const cacheLimit = 256;

	parser.basicURLParse = function (input, options) {
		if (options !== undefined) {
			const usm = new URLStateMachine(input, options.baseURL, options.encodingOverride, options.url, options.stateOverride);
			return usm.failure ? null : usm.url;
		}

		const cacheable = input.length <= 2048;
		let record = cacheable ? parseCache.get(input) : undefined;
		if (record === undefined) {
			record = parseSimpleHttpURL(input) ?? parseSimpleFileURL(input);
			if (record === null) {
				const usm = new URLStateMachine(input);
				record = usm.failure ? null : usm.url;
			}
			if (!cacheable) return record;
			if (parseCache.size === cacheLimit) parseCache.clear();
			parseCache.set(input, record);
		}
		if (record === null) return null;
		// Every caller owns its record. The completed path and IPv6 arrays are
		// immutable: setters replace them and relative parsing copies the base path.
		return {
			scheme: record.scheme, username: record.username, password: record.password,
			host: record.host, port: record.port, path: record.path, query: record.query, fragment: record.fragment,
		};
	};

	parser.setTheUsername = function (url, username) {
		url.username = utf8PercentEncodeString(username, isUserinfoPercentEncode);
	};

	parser.setThePassword = function (url, password) {
		url.password = utf8PercentEncodeString(password, isUserinfoPercentEncode);
	};

	parser.serializeHost = serializeHost;

	parser.cannotHaveAUsernamePasswordPort = cannotHaveAUsernamePasswordPort;

	parser.hasAnOpaquePath = hasAnOpaquePath;

	parser.domainToASCII = function (domain) {
		const result = domainToASCII(domain);
		return result === failure ? "" : result;
	};

	parser.serializeInteger = function (integer) {
		return String(integer);
	};

	return parser;
})();

/** `String.prototype.toWellFormed`: lone surrogates become U+FFFD. */
function toUSV(value: unknown): string {
	return `${value}`.replace(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g, "\uFFFD");
}

/** ERR_INVALID_URL: `TypeError [ERR_INVALID_URL]: Invalid URL` carrying `input` (and `base`). */
function invalidURL(input: unknown, base?: unknown): Error {
	const error: Dynamic = codedError("ERR_INVALID_URL", "Invalid URL", TypeError);
	error.input = input;
	if (base !== undefined && base !== null) error.base = base;
	return error;
}

function invalidTuple(): Error {
	return codedError("ERR_INVALID_TUPLE", "Each query pair must be an iterable [name, value] tuple", TypeError);
}

function invalidSearchParamsThis(): Error {
	return codedError("ERR_INVALID_THIS", 'Value of "this" must be of type URLSearchParams', TypeError);
}

const SymbolIterator: symbol = Symbol.iterator;
const kInspect: symbol = SymbolFor("nodejs.util.inspect.custom");

// application/x-www-form-urlencoded parser (Node's lib/internal/url.js parseParams):
// a flat [name, value, name, value, …] list, percent sequences decoded by
// querystring.unescape only when the field contains a valid one.
function parseParams(qs: string): string[] {
	const out: string[] = [];
	let seenSep = false;
	let buf = "";
	let encoded = false;
	let encodeCheck = 0;
	let i = qs[0] === "?" ? 1 : 0;
	let pairStart = i;
	let lastPos = i;
	for (; i < qs.length; ++i) {
		const code = qs.charCodeAt(i);
		if (code === 0x26 /* & */) {
			if (pairStart === i) {
				lastPos = pairStart = i + 1;
				continue;
			}
			if (lastPos < i) buf += qs.slice(lastPos, i);
			if (encoded) buf = querystring().unescape(buf);
			out.push(buf);
			if (!seenSep) out.push("");
			seenSep = false;
			buf = "";
			encoded = false;
			encodeCheck = 0;
			lastPos = pairStart = i + 1;
			continue;
		}
		if (!seenSep && code === 0x3d /* = */) {
			if (lastPos < i) buf += qs.slice(lastPos, i);
			if (encoded) buf = querystring().unescape(buf);
			out.push(buf);
			seenSep = true;
			buf = "";
			encoded = false;
			encodeCheck = 0;
			lastPos = i + 1;
			continue;
		}
		if (code === 0x2b /* + */) {
			if (lastPos < i) buf += qs.slice(lastPos, i);
			buf += " ";
			lastPos = i + 1;
		} else if (!encoded) {
			if (code === 0x25 /* % */) {
				encodeCheck = 1;
			} else if (encodeCheck > 0) {
				if (infra.isASCIIHex(code)) {
					if (++encodeCheck === 3) encoded = true;
				} else {
					encodeCheck = 0;
				}
			}
		}
	}
	if (pairStart === i) return out;
	if (lastPos < i) buf += qs.slice(lastPos, i);
	if (encoded) buf = querystring().unescape(buf);
	out.push(buf);
	if (!seenSep) out.push("");
	return out;
}

function serializeParams(list: string[]): string {
	let output = "";
	for (let i = 0; i < list.length; i += 2) {
		if (i !== 0) output += "&";
		output += percent.utf8PercentEncodeString(list[i], percent.isURLEncodedPercentEncode, true);
		output += "=";
		output += percent.utf8PercentEncodeString(list[i + 1], percent.isURLEncodedPercentEncode, true);
	}
	return output;
}

let getSearchParamsList: (params: URLSearchParams) => string[];
let setSearchParamsList: (params: URLSearchParams, query: string) => void;
let setSearchParamsContext: (params: URLSearchParams, url: URL) => void;
let urlRecordOf: (url: URL) => URLRecord;
let searchParamsModified: (url: URL) => void;

type IteratorKind = "key" | "value" | "key+value";

class URLSearchParamsIterator {
	#target: URLSearchParams;
	#kind: IteratorKind;
	#index = 0;

	constructor(target: URLSearchParams, kind: IteratorKind) {
		this.#target = target;
		this.#kind = kind;
	}

	next(): IteratorResult<unknown> {
		if (typeof this !== "object" || this === null || !(#target in this)) {
			throw codedError("ERR_INVALID_THIS", 'Value of "this" must be of type URLSearchParamsIterator', TypeError);
		}
		const index = this.#index;
		const values = getSearchParamsList(this.#target);
		if (index >= values.length) return { value: undefined, done: true };
		const name = values[index];
		const value = values[index + 1];
		this.#index = index + 2;
		const result = this.#kind === "key" ? name : this.#kind === "value" ? value : [name, value];
		return { value: result, done: false };
	}

	[SymbolIterator](): this {
		return this;
	}

	get [Symbol.toStringTag](): string {
		return "URLSearchParams Iterator";
	}

	[kInspect](recurseTimes: number | null, ctx: Dynamic): string {
		if (typeof recurseTimes === "number" && recurseTimes < 0) return ctx.stylize("[Object]", "special");
		const innerOpts = { ...ctx };
		if (recurseTimes !== null) innerOpts.depth = recurseTimes - 1;
		const index = this.#index;
		const values = getSearchParamsList(this.#target);
		const output: unknown[] = [];
		for (let i = index; i < values.length; i++) {
			const isKey = (i - index) % 2 === 0;
			if (this.#kind === "key") {
				if (isKey) output.push(values[i]);
			} else if (!isKey) {
				output.push(this.#kind === "value" ? values[i] : [values[i - 1], values[i]]);
			}
		}
		const hasBreak = inspect(output, innerOpts).includes("\n");
		const outputStrs = output.map((item) => inspect(item, innerOpts));
		const outputStr = hasBreak ? `\n  ${outputStrs.join(",\n  ")}` : ` ${outputStrs.join(", ")}`;
		return `URLSearchParams Iterator {${outputStr} }`;
	}
}

export class URLSearchParams {
	#searchParams: string[] = [];
	#context: URL | undefined = undefined;

	static {
		getSearchParamsList = (params) => params.#searchParams;
		setSearchParamsList = (params, query) => {
			params.#searchParams = query === "" ? [] : parseParams(query);
		};
		setSearchParamsContext = (params, url) => {
			params.#context = url;
		};
	}

	constructor(init: unknown = undefined) {
		if (init === null || init === undefined) {
			// An empty list.
		} else if (typeof init === "object" || typeof init === "function") {
			const source: Dynamic = init;
			const method = source[SymbolIterator];
			if (source instanceof URLSearchParams) {
				this.#searchParams = source.#searchParams.slice();
			} else if (method !== null && method !== undefined) {
				if (typeof method !== "function") {
					throw codedError("ERR_ARG_NOT_ITERABLE", "Query pairs must be iterable", TypeError);
				}
				for (const pair of source) {
					if (pair === null || pair === undefined) throw invalidTuple();
					if (Array.isArray(pair)) {
						if (pair.length !== 2) throw invalidTuple();
						this.#searchParams.push(toUSV(pair[0]), toUSV(pair[1]));
					} else {
						if ((typeof pair !== "object" && typeof pair !== "function") || typeof pair[SymbolIterator] !== "function") {
							throw invalidTuple();
						}
						let length = 0;
						for (const element of pair) {
							length++;
							this.#searchParams.push(toUSV(element));
						}
						if (length !== 2) throw invalidTuple();
					}
				}
			} else {
				const visited = new Map<string, number>();
				for (const key in source) {
					if (!Object.hasOwn(source, key)) continue;
					const typedKey = toUSV(key);
					const typedValue = toUSV(source[key]);
					const keyIdx = visited.get(typedKey);
					if (keyIdx !== undefined) {
						this.#searchParams[keyIdx] = typedValue;
					} else {
						visited.set(typedKey, this.#searchParams.push(typedKey, typedValue) - 1);
					}
				}
			}
		} else {
			const text = toUSV(init);
			this.#searchParams = text ? parseParams(text) : [];
		}
	}

	#touch(): void {
		if (this.#context !== undefined) searchParamsModified(this.#context);
	}

	get size(): number {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		return this.#searchParams.length / 2;
	}

	append(name: string, value: string): void {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		if (arguments.length < 2) throw missingArgs("name", "value");
		this.#searchParams.push(toUSV(name), toUSV(value));
		this.#touch();
	}

	delete(name: string, value: unknown = undefined): void {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#searchParams;
		const key = toUSV(name);
		const match = value === undefined ? undefined : toUSV(value);
		const kept: string[] = [];
		for (let i = 0; i < list.length; i += 2) {
			if (list[i] === key && (match === undefined || list[i + 1] === match)) continue;
			kept.push(list[i], list[i + 1]);
		}
		this.#searchParams = kept;
		this.#touch();
	}

	get(name: string): string | null {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#searchParams;
		const key = toUSV(name);
		for (let i = 0; i < list.length; i += 2) {
			if (list[i] === key) return list[i + 1];
		}
		return null;
	}

	getAll(name: string): string[] {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#searchParams;
		const key = toUSV(name);
		const values: string[] = [];
		for (let i = 0; i < list.length; i += 2) {
			if (list[i] === key) values.push(list[i + 1]);
		}
		return values;
	}

	has(name: string, value: unknown = undefined): boolean {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#searchParams;
		const key = toUSV(name);
		const match = value === undefined ? undefined : toUSV(value);
		for (let i = 0; i < list.length; i += 2) {
			if (list[i] === key && (match === undefined || list[i + 1] === match)) return true;
		}
		return false;
	}

	set(name: string, value: string): void {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		if (arguments.length < 2) throw missingArgs("name", "value");
		const list = this.#searchParams;
		const key = toUSV(name);
		const text = toUSV(value);
		const kept: string[] = [];
		let found = false;
		for (let i = 0; i < list.length; i += 2) {
			if (list[i] !== key) {
				kept.push(list[i], list[i + 1]);
			} else if (!found) {
				kept.push(key, text);
				found = true;
			}
		}
		if (!found) kept.push(key, text);
		this.#searchParams = kept;
		this.#touch();
	}

	/** A stable sort of the pairs by name, comparing UTF-16 code units. */
	sort(): void {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		const list = this.#searchParams;
		const pairs: [string, string][] = [];
		for (let i = 0; i < list.length; i += 2) pairs.push([list[i], list[i + 1]]);
		pairs.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
		const sorted: string[] = [];
		for (const pair of pairs) sorted.push(pair[0], pair[1]);
		this.#searchParams = sorted;
		this.#touch();
	}

	entries(): URLSearchParamsIterator {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		return new URLSearchParamsIterator(this, "key+value");
	}

	forEach(callback: (value: string, name: string, params: URLSearchParams) => void, thisArg: unknown = undefined): void {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		validateFunction(callback, "callback");
		let list = this.#searchParams;
		let i = 0;
		while (i < list.length) {
			callback.call(thisArg, list[i + 1], list[i], this);
			list = this.#searchParams;
			i += 2;
		}
	}

	keys(): URLSearchParamsIterator {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		return new URLSearchParamsIterator(this, "key");
	}

	values(): URLSearchParamsIterator {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		return new URLSearchParamsIterator(this, "value");
	}

	[SymbolIterator](): URLSearchParamsIterator {
		return this.entries();
	}

	toString(): string {
		if (!(#searchParams in this)) throw invalidSearchParamsThis();
		return serializeParams(this.#searchParams);
	}

	get [Symbol.toStringTag](): string {
		return "URLSearchParams";
	}

	[kInspect](recurseTimes: number | null, ctx: Dynamic): string {
		if (typeof recurseTimes === "number" && recurseTimes < 0) return ctx.stylize("[Object]", "special");
		const separator = ", ";
		const innerOpts = { ...ctx };
		if (recurseTimes !== null) innerOpts.depth = recurseTimes - 1;
		const list = this.#searchParams;
		const output: string[] = [];
		for (let i = 0; i < list.length; i += 2) {
			output.push(`${inspect(list[i], innerOpts)} => ${inspect(list[i + 1], innerOpts)}`);
		}
		let length = -separator.length;
		for (const item of output) length += item.replace(/\u001b\[\d\d?m/g, "").length + separator.length;
		if (length > ctx.breakLength) return `URLSearchParams {\n  ${output.join(",\n  ")} }`;
		if (output.length) return `URLSearchParams { ${output.join(separator)} }`;
		return "URLSearchParams {}";
	}
}

/** Marks a `new URL(record, undefined, kParsedRecord)` call made with an already parsed record. */
const kParsedRecord = Symbol("kParsedRecord");

/** The record of `input` against `base`, `null` when either fails to parse. */
function parseWithBase(input: unknown, base: unknown): URLRecord | null {
	let baseRecord: URLRecord | null | undefined;
	if (base !== undefined) {
		baseRecord = parser.basicURLParse(`${base}`);
		if (baseRecord === null) return null;
	}
	return baseRecord === undefined ? parser.basicURLParse(`${input}`) : parser.basicURLParse(`${input}`, { baseURL: baseRecord });
}

/** Drops the trailing spaces of an opaque path once neither a query nor a fragment follows it. */
function stripTrailingSpacesFromOpaquePath(record: URLRecord): void {
	if (typeof record.path === "string" && record.query === null && record.fragment === null) {
		record.path = record.path.replace(/ +$/, "");
	}
}

export class URL {
	#record: URLRecord;
	#searchParams: URLSearchParams | undefined = undefined;

	static {
		// The Web IDL constructor has one required argument. Use rest arguments
		// below to check arity without materializing x2's full arguments object.
		ObjectDefineProperty(this, "length", { value: 1, configurable: true });
		urlRecordOf = (url) => url.#record;
		searchParamsModified = (url) => {
			const query = url.#searchParams === undefined ? "" : serializeParams(getSearchParamsList(url.#searchParams));
			url.#record.query = query === "" ? null : query;
			stripTrailingSpacesFromOpaquePath(url.#record);
		};
	}

	constructor(...args: [input: unknown, base?: unknown, parsed?: unknown]) {
		if (!args.length) throw missingArgs("url");
		const input = args[0];
		const base = args[1];
		if (args[2] === kParsedRecord) {
			this.#record = input as URLRecord;
			return;
		}
		const text = typeof input === "string" ? input : `${input}`;
		let baseRecord: URLRecord | null | undefined;
		let baseText: string | undefined;
		if (base !== undefined) {
			baseText = `${base}`;
			baseRecord = parser.basicURLParse(baseText);
			if (baseRecord === null) throw invalidURL(text, baseText);
		}
		const record = baseRecord === undefined ? parser.basicURLParse(text) : parser.basicURLParse(text, { baseURL: baseRecord });
		if (record === null) throw invalidURL(text, baseText);
		this.#record = record;
	}

	static parse(input: unknown, base: unknown = undefined): URL | null {
		if (arguments.length === 0) throw missingArgs("url");
		const record = parseWithBase(input, base);
		return record === null ? null : new URL(record, undefined, kParsedRecord);
	}

	static canParse(input: unknown, base: unknown = undefined): boolean {
		if (arguments.length === 0) throw missingArgs("url");
		return parseWithBase(input, base) !== null;
	}

	[kInspect](depth: number | null, opts: Dynamic): unknown {
		if (typeof depth === "number" && depth < 0) return this;
		const obj: Dynamic = {
			href: this.href,
			origin: this.origin,
			protocol: this.protocol,
			username: this.username,
			password: this.password,
			host: this.host,
			hostname: this.hostname,
			port: this.port,
			pathname: this.pathname,
			search: this.search,
			searchParams: this.searchParams,
			hash: this.hash,
		};
		return `${this.constructor.name} ${inspect(obj, opts)}`;
	}

	#reloadSearchParams(): void {
		if (this.#searchParams !== undefined) setSearchParamsList(this.#searchParams, this.#record.query ?? "");
	}

	toString(): string {
		return parser.serializeURL(this.#record);
	}

	get href(): string {
		return parser.serializeURL(this.#record);
	}

	set href(value: string) {
		const text = `${value}`;
		const record = parser.basicURLParse(text);
		if (record === null) throw invalidURL(text);
		this.#record = record;
		this.#reloadSearchParams();
	}

	get origin(): string {
		return parser.serializeURLOrigin(this.#record);
	}

	get protocol(): string {
		return `${this.#record.scheme}:`;
	}

	set protocol(value: string) {
		parser.basicURLParse(`${toUSV(value)}:`, { url: this.#record, stateOverride: "scheme start" });
	}

	get username(): string {
		return this.#record.username;
	}

	set username(value: string) {
		if (!parser.cannotHaveAUsernamePasswordPort(this.#record)) parser.setTheUsername(this.#record, toUSV(value));
	}

	get password(): string {
		return this.#record.password;
	}

	set password(value: string) {
		if (!parser.cannotHaveAUsernamePasswordPort(this.#record)) parser.setThePassword(this.#record, toUSV(value));
	}

	get host(): string {
		const record = this.#record;
		if (record.host === null) return "";
		const host = parser.serializeHost(record.host);
		return record.port === null ? host : `${host}:${record.port}`;
	}

	set host(value: string) {
		if (!parser.hasAnOpaquePath(this.#record)) {
			parser.basicURLParse(toUSV(value), { url: this.#record, stateOverride: "host" });
		}
	}

	get hostname(): string {
		const host = this.#record.host;
		return typeof host === "string" ? host : host === null ? "" : parser.serializeHost(host);
	}

	set hostname(value: string) {
		if (!parser.hasAnOpaquePath(this.#record)) {
			parser.basicURLParse(toUSV(value), { url: this.#record, stateOverride: "hostname" });
		}
	}

	get port(): string {
		return this.#record.port === null ? "" : String(this.#record.port);
	}

	set port(value: string) {
		if (parser.cannotHaveAUsernamePasswordPort(this.#record)) return;
		const text = toUSV(value);
		if (text === "") this.#record.port = null;
		else parser.basicURLParse(text, { url: this.#record, stateOverride: "port" });
	}

	get pathname(): string {
		return parser.serializePath(this.#record);
	}

	set pathname(value: string) {
		if (parser.hasAnOpaquePath(this.#record)) return;
		this.#record.path = [];
		parser.basicURLParse(toUSV(value), { url: this.#record, stateOverride: "path start" });
	}

	get search(): string {
		const query = this.#record.query;
		return query === null || query === "" ? "" : `?${query}`;
	}

	set search(value: string) {
		const text = toUSV(value);
		if (text === "") {
			this.#record.query = null;
			stripTrailingSpacesFromOpaquePath(this.#record);
		} else {
			this.#record.query = "";
			parser.basicURLParse(text[0] === "?" ? text.slice(1) : text, { url: this.#record, stateOverride: "query" });
		}
		this.#reloadSearchParams();
	}

	get searchParams(): URLSearchParams {
		if (this.#searchParams === undefined) {
			const params = new URLSearchParams(this.#record.query ?? "");
			setSearchParamsContext(params, this);
			this.#searchParams = params;
		}
		return this.#searchParams;
	}

	get hash(): string {
		const fragment = this.#record.fragment;
		return fragment === null || fragment === "" ? "" : `#${fragment}`;
	}

	set hash(value: string) {
		const text = toUSV(value);
		if (text === "") {
			this.#record.fragment = null;
			stripTrailingSpacesFromOpaquePath(this.#record);
		} else {
			this.#record.fragment = "";
			parser.basicURLParse(text[0] === "#" ? text.slice(1) : text, { url: this.#record, stateOverride: "fragment" });
		}
	}

	toJSON(): string {
		return parser.serializeURL(this.#record);
	}

	get [Symbol.toStringTag](): string {
		return "URL";
	}
}

/** Node's `isURL`: the shape of a WHATWG URL (and not of a legacy `Url`). */
function isURL(value: Dynamic): boolean {
	return Boolean(value?.href && value.protocol && value.auth === undefined && value.path === undefined);
}

/** `url.domainToASCII(domain)`: the ASCII serialization of a host, or `''` when it is invalid. */
export function domainToASCII(domain: unknown): string {
	if (arguments.length < 1) throw missingArgs("domain");
	const record = parser.basicURLParse(`ws://${domain}`);
	return record === null || record.host === null ? "" : parser.serializeHost(record.host);
}

/** `url.domainToUnicode(domain)`: the Unicode serialization of a host, or `''` when it is invalid. */
export function domainToUnicode(domain: unknown): string {
	if (arguments.length < 1) throw missingArgs("domain");
	const record = parser.basicURLParse(`ws://${domain}`);
	if (record === null || record.host === null) return "";
	const host = parser.serializeHost(record.host);
	return typeof record.host === "string" ? toUnicode(host) : host;
}

/** `url.urlToHttpOptions(url)`: an `http.request` options object for a URL. */
export function urlToHttpOptions(url: Dynamic): Dynamic {
	validateObject(url, "url", kValidateObjectAllowObjects);
	const { hostname, pathname, port, username, password, search } = url;
	const options: Dynamic = {
		__proto__: null,
		...url, // Match Node's own enumerable extensions, including symbol keys.
		protocol: url.protocol,
		hostname: hostname && hostname[0] === "[" ? hostname.slice(1, -1) : hostname,
		hash: url.hash,
		search,
		pathname,
		path: `${pathname || ""}${search || ""}`,
		href: url.href,
	};
	if (port !== "") options.port = Number(port);
	if (username || password) options.auth = `${decodeURIComponent(username)}:${decodeURIComponent(password)}`;
	return options;
}

function invalidFileURLPath(reason: string, input?: unknown): Error {
	const error: Dynamic = codedError("ERR_INVALID_FILE_URL_PATH", `File URL path ${reason}`, TypeError);
	if (input !== undefined) error.input = input;
	return error;
}

function fileURL(path: unknown): Dynamic {
	let url: Dynamic = path;
	if (typeof path === "string") url = new URL(path);
	else if (!isURL(path)) throw invalidArgType("path", ["string", "URL"], path);
	if (url.protocol !== "file:") {
		throw codedError("ERR_INVALID_URL_SCHEME", "The URL must be of scheme file", TypeError);
	}
	return url;
}

function invalidFileURLHost(): Error {
	return codedError(
		"ERR_INVALID_FILE_URL_HOST",
		`File URL host must be "localhost" or empty on ${sys.platform.replace(/\d+$/, "")}`,
		TypeError,
	);
}

/** Whether `pathname` has `%2F` (and `%5C` on Windows) at `n`. */
function encodedSeparatorAt(pathname: string, n: number, windows: boolean): boolean {
	const third = (pathname.codePointAt(n + 2) ?? 0) | 0x20;
	return (pathname[n + 1] === "2" && third === 102) || (windows && pathname[n + 1] === "5" && third === 99);
}

/** `url.fileURLToPath(url, {windows})`. */
export function fileURLToPath(path: unknown, options: Dynamic = undefined): string {
	const windows: boolean = options?.windows ?? isWindows;
	const url = fileURL(path);
	const hostname: string = url.hostname;
	let pathname: string = url.pathname;
	if (!windows && hostname !== "") throw invalidFileURLHost();
	for (let n = 0; n < pathname.length; n++) {
		if (pathname[n] === "%" && encodedSeparatorAt(pathname, n, windows)) {
			throw invalidFileURLPath(windows ? "must not include encoded \\ or / characters" : "must not include encoded / characters", url);
		}
	}
	if (!windows) return pathname.includes("%") ? decodeURIComponent(pathname) : pathname;
	pathname = pathname.replace(/\//g, "\\");
	if (pathname.includes("%")) pathname = decodeURIComponent(pathname);
	if (hostname !== "") return `\\\\${domainToUnicode(hostname)}${pathname}`;
	const letter = (pathname.codePointAt(1) ?? 0) | 0x20;
	if (letter < 0x61 || letter > 0x7a || pathname.charAt(2) !== ":") throw invalidFileURLPath("must be absolute", url);
	return pathname.slice(1);
}

/** `url.fileURLToPathBuffer(url, {windows})`: the path bytes, percent sequences decoded literally. */
export function fileURLToPathBuffer(path: unknown, options: Dynamic = undefined): Buffer {
	const windows: boolean = options?.windows ?? isWindows;
	const url = fileURL(path);
	const hostname: string = url.hostname;
	let pathname: string = url.pathname;
	if (!windows) {
		if (hostname !== "") throw invalidFileURLHost();
		const bytes = percent.percentDecodeString(pathname);
		return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.length);
	}
	pathname = pathname.replace(/\//g, "\\");
	const bytes = percent.percentDecodeString(pathname);
	const decoded = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.length);
	if (hostname !== "") {
		return Buffer.concat([Buffer.from("\\\\", "latin1"), Buffer.from(domainToUnicode(hostname), "utf8"), decoded]);
	}
	const letter = decoded[1] | 0x20;
	if (letter < 0x61 || letter > 0x7a || decoded[2] !== 0x3a) throw invalidFileURLPath("must be absolute", url);
	return decoded.subarray(1);
}

/** Percent-encodes the characters a file path keeps literally but a URL path cannot hold. */
function encodePathChars(filepath: string, windows: boolean): string {
	// The file-path escapes include more ASCII punctuation than the URL path encode set.
	// Ordinary ASCII paths need no per-character JS work.
	// The URL parser drops trailing C0 controls except the ones already escaped by
	// the file-path encoder (NUL, tab, CR, LF). A trailing space is escaped too.
	return filepath.replace(/[\x01-\x08\x0b\x0c\x0e-\x1f]+$/, "").replace(/[\x00-\x20"#%<>?\[\\\]^`{|}~\x7f]|[^\x00-\x7f]+/g, (c) => {
		if (windows && c === "\\") return "/";
		const code = c.charCodeAt(0);
		if (code < 128) return `%${code.toString(16).toUpperCase().padStart(2, "0")}`;
		return encodeURIComponent(toUSV(c));
	});
}

function fileRecord(path: string[]): URLRecord {
	return { scheme: "file", username: "", password: "", host: "", port: null, path, query: null, fragment: null };
}

/** `url.pathToFileURL(path, {windows})`. */
export function pathToFileURL(filepath: unknown, options: Dynamic = undefined): URL {
	if (typeof filepath !== "string") throw invalidArgType("path", "string", filepath);
	const windows: boolean = options?.windows ?? isWindows;
	const isUNC = windows && filepath.startsWith("\\\\");
	let resolved = isUNC ? filepath : windows ? win32.resolve(filepath) : posix.resolve(filepath);
	let record: URLRecord;
	if (isUNC || (windows && resolved.startsWith("\\\\"))) {
		const prefixLength = resolved.startsWith("\\\\?\\UNC\\") ? 8 : 2;
		const hostnameEndIndex = resolved.indexOf("\\", prefixLength);
		if (hostnameEndIndex === -1) throw invalidArgValue("path", resolved, "Missing UNC resource path");
		if (hostnameEndIndex === 2) throw invalidArgValue("path", resolved, "Empty UNC servername");
		const hostname = resolved.slice(prefixLength, hostnameEndIndex);
		const tail = resolved.slice(hostnameEndIndex);
		record = fileRecord([]);
		if (parser.basicURLParse(toUSV(hostname), { url: record, stateOverride: "file host" }) === null) {
			throw invalidURL(tail, hostname);
		}
		// Raw UNC tails have not gone through path.resolve; the URL path state
		// handles dot segments without collapsing empty segments.
		parser.basicURLParse(encodePathChars(tail, true), { url: record, stateOverride: "path start" });
	} else {
		const last = filepath.charCodeAt(filepath.length - 1);
		if ((last === 0x2f || (windows && last === 0x5c)) && resolved[resolved.length - 1] !== (isWindows ? "\\" : "/")) resolved += "/";
		const pathname = encodePathChars(resolved, windows);
		record = fileRecord((pathname.startsWith("/") ? pathname.slice(1) : pathname).split("/"));
	}
	return new URL(record, undefined, kParsedRecord);
}

// ---------------------------------------------------------------------------
// Legacy API (Node.js lib/url.js).
// ---------------------------------------------------------------------------

const hostlessProtocol: Record<string, true> = { javascript: true, "javascript:": true };
const slashedProtocol: Record<string, true> = {
	http: true, "http:": true, https: true, "https:": true, ftp: true, "ftp:": true, gopher: true, "gopher:": true,
	file: true, "file:": true, ws: true, "ws:": true, wss: true, "wss:": true,
};
const unsafeProtocol: Record<string, true> = { javascript: true, "javascript:": true };

const protocolPattern = /^[a-z0-9.+-]+:/i;
const portPattern = /:[0-9]*$/;
const hostPattern = /^\/\/[^@/]+@[^@/]+/;
const simplePathPattern = /^(\/\/?(?!\/)[^?\s]*)(\?[^\s]*)?$/;
const hostnameMaxLen = 255;
const forbiddenHostChars = /[\0\t\n\r #%/:<>?@[\\\]^|]/;
const forbiddenHostCharsIpv6 = /[\0\t\n\r #%/<>?@\\^|]/;

let urlParseWarned = false;

function isIpv6Hostname(hostname: string): boolean {
	return hostname.charCodeAt(0) === 0x5b && hostname.charCodeAt(hostname.length - 1) === 0x5d;
}

/** Node's legacy `url.parse` result. */
export class Url {
	protocol: string | null = null;
	slashes: boolean | null = null;
	auth: string | null = null;
	host: string | null = null;
	port: string | null = null;
	hostname: string | null = null;
	hash: string | null = null;
	search: string | null = null;
	query: Dynamic = null;
	pathname: string | null = null;
	path: string | null = null;
	href: string | null = null;

	parse(url: unknown, parseQueryString?: boolean, slashesDenoteHost?: boolean): this {
		if (typeof url !== "string") throw invalidArgType("url", "string", url);
		// Back slashes before the query string become forward slashes; surrounding
		// whitespace is trimmed.
		let hasHash = false;
		let hasAt = false;
		let start = -1;
		let end = -1;
		let rest = "";
		let lastPos = 0;
		for (let i = 0, inWs = false, split = false; i < url.length; ++i) {
			const code = url.charCodeAt(i);
			const isWs = code < 33 || code === 0xa0 || code === 0xfeff;
			if (start === -1) {
				if (isWs) continue;
				lastPos = start = i;
			} else if (inWs) {
				if (!isWs) {
					end = -1;
					inWs = false;
				}
			} else if (isWs) {
				end = i;
				inWs = true;
			}
			if (!split) {
				switch (code) {
					case 0x40: // @
						hasAt = true;
						break;
					case 0x23: // #
						hasHash = true;
						split = true;
						break;
					case 0x3f: // ?
						split = true;
						break;
					case 0x5c: // \
						if (i - lastPos > 0) rest += url.slice(lastPos, i);
						rest += "/";
						lastPos = i + 1;
						break;
				}
			} else if (!hasHash && code === 0x23) {
				hasHash = true;
			}
		}
		if (start !== -1) {
			if (lastPos === start) {
				if (end === -1) rest = start === 0 ? url : url.slice(start);
				else rest = url.slice(start, end);
			} else if (end === -1 && lastPos < url.length) {
				rest += url.slice(lastPos);
			} else if (end !== -1 && lastPos < end) {
				rest += url.slice(lastPos, end);
			}
		}

		if (!slashesDenoteHost && !hasHash && !hasAt) {
			const simplePath = simplePathPattern.exec(rest);
			if (simplePath) {
				this.path = rest;
				this.href = rest;
				this.pathname = simplePath[1];
				if (simplePath[2]) {
					this.search = simplePath[2];
					this.query = parseQueryString ? querystring().parse(this.search.slice(1)) : this.search.slice(1);
				} else if (parseQueryString) {
					this.search = null;
					this.query = Object.create(null);
				}
				return this;
			}
		}

		const protoMatch = protocolPattern.exec(rest);
		let proto: string | undefined;
		let lowerProto: string | undefined;
		if (protoMatch) {
			proto = protoMatch[0];
			lowerProto = proto.toLowerCase();
			this.protocol = lowerProto;
			rest = rest.slice(proto.length);
		}

		let slashes = false;
		if (slashesDenoteHost || proto || hostPattern.test(rest)) {
			slashes = rest.charCodeAt(0) === 0x2f && rest.charCodeAt(1) === 0x2f;
			if (slashes && !(proto && hostlessProtocol[lowerProto as string] === true)) {
				rest = rest.slice(2);
				this.slashes = true;
			}
		}

		if (hostlessProtocol[lowerProto as string] !== true && (slashes || (proto && slashedProtocol[proto] !== true))) {
			// The first /, ? or # ends the host; the last @ before it ends the auth.
			let hostEnd = -1;
			let atSign = -1;
			let nonHost = -1;
			for (let i = 0; i < rest.length; ++i) {
				switch (rest.charCodeAt(i)) {
					case 0x09:
					case 0x0a:
					case 0x0d:
						rest = rest.slice(0, i) + rest.slice(i + 1);
						i -= 1;
						break;
					case 0x20:
					case 0x22:
					case 0x25:
					case 0x27:
					case 0x3b:
					case 0x3c:
					case 0x3e:
					case 0x5c:
					case 0x5e:
					case 0x60:
					case 0x7b:
					case 0x7c:
					case 0x7d:
						if (nonHost === -1) nonHost = i;
						break;
					case 0x23:
					case 0x2f:
					case 0x3f:
						if (nonHost === -1) nonHost = i;
						hostEnd = i;
						break;
					case 0x40:
						atSign = i;
						nonHost = -1;
						break;
				}
				if (hostEnd !== -1) break;
			}
			let hostStart = 0;
			if (atSign !== -1) {
				this.auth = decodeURIComponent(rest.slice(0, atSign));
				hostStart = atSign + 1;
			}
			if (nonHost === -1) {
				this.host = rest.slice(hostStart);
				rest = "";
			} else {
				this.host = rest.slice(hostStart, nonHost);
				rest = rest.slice(nonHost);
			}

			this.parseHost();
			if (typeof this.hostname !== "string") this.hostname = "";
			const hostname: string = this.hostname;
			const ipv6Hostname = isIpv6Hostname(hostname);
			if (!ipv6Hostname) rest = getHostname(this, rest, hostname, url);

			if ((this.hostname as string).length > hostnameMaxLen) {
				this.hostname = "";
			} else {
				this.hostname = (this.hostname as string).toLowerCase();
			}

			if (this.hostname !== "") {
				if (ipv6Hostname) {
					if (forbiddenHostCharsIpv6.test(this.hostname)) throw invalidURL(url);
				} else {
					this.hostname = parser.domainToASCII(this.hostname);
					if (this.hostname === "" || forbiddenHostChars.test(this.hostname)) throw invalidURL(url);
				}
			}

			const p = this.port ? `:${this.port}` : "";
			const h = this.hostname || "";
			this.host = h + p;

			if (ipv6Hostname) {
				this.hostname = (this.hostname as string).slice(1, -1);
				if (rest[0] !== "/") rest = `/${rest}`;
			}
		}

		if (unsafeProtocol[lowerProto as string] !== true) rest = autoEscapeStr(rest);

		let questionIdx = -1;
		let hashIdx = -1;
		for (let i = 0; i < rest.length; ++i) {
			const code = rest.charCodeAt(i);
			if (code === 0x23) {
				this.hash = rest.slice(i);
				hashIdx = i;
				break;
			} else if (code === 0x3f && questionIdx === -1) {
				questionIdx = i;
			}
		}

		if (questionIdx !== -1) {
			if (hashIdx === -1) {
				this.search = rest.slice(questionIdx);
				this.query = rest.slice(questionIdx + 1);
			} else {
				this.search = rest.slice(questionIdx, hashIdx);
				this.query = rest.slice(questionIdx + 1, hashIdx);
			}
			if (parseQueryString) this.query = querystring().parse(this.query);
		} else if (parseQueryString) {
			this.search = null;
			this.query = Object.create(null);
		}

		const useQuestionIdx = questionIdx !== -1 && (hashIdx === -1 || questionIdx < hashIdx);
		const firstIdx = useQuestionIdx ? questionIdx : hashIdx;
		if (firstIdx === -1) {
			if (rest.length > 0) this.pathname = rest;
		} else if (firstIdx > 0) {
			this.pathname = rest.slice(0, firstIdx);
		}
		if (slashedProtocol[lowerProto as string] === true && this.hostname && !this.pathname) this.pathname = "/";

		if (this.pathname || this.search) this.path = (this.pathname || "") + (this.search || "");

		this.href = this.format();
		return this;
	}

	format(): string {
		let auth = this.auth || "";
		if (auth) auth = `${encodeURIComponent(auth).replace(/%3A/g, ":")}@`;

		let protocol = this.protocol || "";
		if (protocol && protocol.charCodeAt(protocol.length - 1) !== 0x3a) protocol += ":";

		let pathname = this.pathname || "";
		let hash = this.hash || "";
		let host = "";
		let query = "";

		if (this.host) {
			host = auth + this.host;
		} else if (this.hostname) {
			host = auth + (this.hostname.includes(":") && !isIpv6Hostname(this.hostname) ? `[${this.hostname}]` : this.hostname);
			if (this.port) host += `:${this.port}`;
		}

		if (this.query !== null && typeof this.query === "object") query = querystring().stringify(this.query);
		let search = this.search || (query && `?${query}`) || "";

		if (pathname.includes("#") || pathname.includes("?")) {
			pathname = pathname.replace(/[#?]/g, (c) => (c === "#" ? "%23" : "%3F"));
		}

		// Only the slashed protocols get the `//`, unless they had them to begin with.
		if (this.slashes || slashedProtocol[protocol] === true) {
			if (this.slashes || host) {
				if (pathname && pathname.charCodeAt(0) !== 0x2f) pathname = `/${pathname}`;
				host = `//${host}`;
			} else if (protocol.length >= 4 && protocol.startsWith("file")) {
				host = "//";
			}
		}

		search = search.replace(/#/g, "%23");
		if (hash && hash.charCodeAt(0) !== 0x23) hash = `#${hash}`;
		if (search && search.charCodeAt(0) !== 0x3f) search = `?${search}`;

		return protocol + host + pathname + search + hash;
	}

	resolve(relative: string): string {
		return this.resolveObject(urlParse(relative, false, true)).format();
	}

	resolveObject(relative: string | Url): Url {
		let rel: Url;
		if (typeof relative === "string") {
			rel = new Url();
			rel.parse(relative, false, true);
		} else {
			rel = relative;
		}

		const result = new Url();
		Object.assign(result, this);

		// The hash always comes from the relative URL, even when it is empty.
		result.hash = rel.hash;

		if (rel.href === "") {
			result.href = result.format();
			return result;
		}

		// `//foo/bar` keeps only the protocol.
		if (rel.slashes && !rel.protocol) {
			for (const key in rel) {
				if (key !== "protocol") (result as Dynamic)[key] = (rel as Dynamic)[key];
			}
			if (slashedProtocol[result.protocol as string] === true && result.hostname && !result.pathname) {
				result.path = result.pathname = "/";
			}
			result.href = result.format();
			return result;
		}

		if (rel.protocol && rel.protocol !== result.protocol) {
			if (slashedProtocol[rel.protocol] !== true) {
				Object.assign(result, rel);
				result.href = result.format();
				return result;
			}
			result.protocol = rel.protocol;
			if (!rel.host && !/^file:?$/.test(rel.protocol) && hostlessProtocol[rel.protocol] !== true) {
				const relPath = (rel.pathname || "").split("/");
				while (relPath.length && !(rel.host = relPath.shift() as string));
				rel.host ||= "";
				rel.hostname ||= "";
				if (relPath[0] !== "") relPath.unshift("");
				if (relPath.length < 2) relPath.unshift("");
				result.pathname = relPath.join("/");
			} else {
				result.pathname = rel.pathname;
			}
			result.search = rel.search;
			result.query = rel.query;
			result.host = rel.host || "";
			result.auth = rel.auth;
			result.hostname = rel.hostname || rel.host;
			result.port = rel.port;
			if (result.pathname || result.search) result.path = (result.pathname || "") + (result.search || "");
			result.slashes ||= rel.slashes;
			result.href = result.format();
			return result;
		}

		const isSourceAbs = Boolean(result.pathname && result.pathname.charAt(0) === "/");
		const isRelAbs = Boolean(rel.host || (rel.pathname && rel.pathname.charAt(0) === "/"));
		let mustEndAbs = Boolean(isRelAbs || isSourceAbs || (result.host && rel.pathname));
		const removeAllDots = mustEndAbs;
		let srcPath: string[] = (result.pathname && result.pathname.split("/")) || [];
		const relPath: string[] = (rel.pathname && rel.pathname.split("/")) || [];
		const noLeadingSlashes = Boolean(result.protocol && slashedProtocol[result.protocol] !== true);

		// Relative links in a non-slashed URL may climb into the host.
		if (noLeadingSlashes) {
			result.hostname = "";
			result.port = null;
			if (result.host) {
				if (srcPath[0] === "") srcPath[0] = result.host;
				else srcPath.unshift(result.host);
			}
			result.host = "";
			if (rel.protocol) {
				rel.hostname = null;
				rel.port = null;
				result.auth = null;
				if (rel.host) {
					if (relPath[0] === "") relPath[0] = rel.host;
					else relPath.unshift(rel.host);
				}
				rel.host = null;
			}
			mustEndAbs &&= relPath[0] === "" || srcPath[0] === "";
		}

		if (isRelAbs) {
			if (rel.host || rel.host === "") {
				if (result.host !== rel.host) result.auth = null;
				result.host = rel.host;
				result.port = rel.port;
			}
			if (rel.hostname || rel.hostname === "") {
				if (result.hostname !== rel.hostname) result.auth = null;
				result.hostname = rel.hostname;
			}
			result.search = rel.search;
			result.query = rel.query;
			srcPath = relPath;
		} else if (relPath.length) {
			srcPath.pop();
			srcPath = srcPath.concat(relPath);
			result.search = rel.search;
			result.query = rel.query;
		} else if (rel.search !== null && rel.search !== undefined) {
			if (noLeadingSlashes) {
				result.hostname = result.host = srcPath.shift() as string;
				const authInHost = result.host && result.host.indexOf("@") > 0 && result.host.split("@");
				if (authInHost) {
					result.auth = authInHost.shift() as string;
					result.host = result.hostname = authInHost.shift() as string;
				}
			}
			result.search = rel.search;
			result.query = rel.query;
			if (result.pathname !== null || result.search !== null) {
				result.path = (result.pathname ? result.pathname : "") + (result.search ? result.search : "");
			}
			result.href = result.format();
			return result;
		}

		if (!srcPath.length) {
			result.pathname = null;
			result.path = result.search ? `/${result.search}` : null;
			result.href = result.format();
			return result;
		}

		// A path ending in `.` or `..` gets a trailing slash; anything else non-slashy does not.
		let last = srcPath[srcPath.length - 1];
		const hasTrailingSlash = Boolean(
			((result.host || rel.host || srcPath.length > 1) && (last === "." || last === "..")) || last === "",
		);

		let up = 0;
		for (let i = srcPath.length - 1; i >= 0; i--) {
			last = srcPath[i];
			if (last === ".") {
				srcPath.splice(i, 1);
			} else if (last === "..") {
				srcPath.splice(i, 1);
				up++;
			} else if (up) {
				srcPath.splice(i, 1);
				up--;
			}
		}

		if (!mustEndAbs && !removeAllDots) {
			while (up--) srcPath.unshift("..");
		}

		if (mustEndAbs && srcPath[0] !== "" && (!srcPath[0] || srcPath[0].charAt(0) !== "/")) srcPath.unshift("");

		if (hasTrailingSlash && !srcPath.join("/").endsWith("/")) srcPath.push("");

		const isAbsolute = srcPath[0] === "" || Boolean(srcPath[0] && srcPath[0].charAt(0) === "/");

		if (noLeadingSlashes) {
			result.hostname = result.host = isAbsolute ? "" : srcPath.length ? (srcPath.shift() as string) : "";
			const authInHost = result.host && result.host.indexOf("@") > 0 ? result.host.split("@") : false;
			if (authInHost) {
				result.auth = authInHost.shift() as string;
				result.host = result.hostname = authInHost.shift() as string;
			}
		}

		mustEndAbs ||= Boolean(result.host && srcPath.length);

		if (mustEndAbs && !isAbsolute) srcPath.unshift("");

		if (!srcPath.length) {
			result.pathname = null;
			result.path = null;
		} else {
			result.pathname = srcPath.join("/");
		}

		if (result.pathname !== null || result.search !== null) {
			result.path = (result.pathname ? result.pathname : "") + (result.search ? result.search : "");
		}
		result.auth = rel.auth || result.auth;
		result.slashes ||= rel.slashes;
		result.href = result.format();
		return result;
	}

	parseHost(): void {
		let host = this.host as string;
		const portMatch = portPattern.exec(host);
		if (portMatch) {
			const port = portMatch[0];
			if (port !== ":") this.port = port.slice(1);
			host = host.slice(0, host.length - port.length);
		}
		if (host) this.hostname = host;
	}
}

function getHostname(self: Url, rest: string, hostname: string, url: string): string {
	for (let i = 0; i < hostname.length; ++i) {
		const code = hostname.charCodeAt(i);
		const isValid = code !== 0x2f && code !== 0x5c && code !== 0x23 && code !== 0x3f && code !== 0x3a;
		if (!isValid) {
			// Node passes its arguments in this order, so the message reads
			// "The argument 'url' <url>. Received 'Invalid port in url'".
			if (code === 0x3a) throw invalidArgValue("url", "Invalid port in url", url);
			self.hostname = hostname.slice(0, i);
			return `/${hostname.slice(i)}${rest}`;
		}
	}
	return rest;
}

// The RFC 2396 delimiters and unwise characters, plus `'`, escaped by `url.parse`.
const escapedCodes: { [code: number]: string } = {
	0x09: "%09", 0x0a: "%0A", 0x0d: "%0D", 0x20: "%20", 0x22: "%22", 0x27: "%27", 0x3c: "%3C", 0x3e: "%3E",
	0x5c: "%5C", 0x5e: "%5E", 0x60: "%60", 0x7b: "%7B", 0x7c: "%7C", 0x7d: "%7D",
};

function autoEscapeStr(rest: string): string {
	let escaped = "";
	let lastEscapedPos = 0;
	for (let i = 0; i < rest.length; ++i) {
		const escapedChar = escapedCodes[rest.charCodeAt(i)];
		if (escapedChar !== undefined) {
			if (i > lastEscapedPos) escaped += rest.slice(lastEscapedPos, i);
			escaped += escapedChar;
			lastEscapedPos = i + 1;
		}
	}
	if (lastEscapedPos === 0) return rest;
	if (lastEscapedPos < rest.length) escaped += rest.slice(lastEscapedPos);
	return escaped;
}

function urlParse(url: unknown, parseQueryString?: boolean, slashesDenoteHost?: boolean): Url {
	if (!urlParseWarned) {
		urlParseWarned = true;
		(globalThis as Dynamic).process.emitWarning(
			"`url.parse()` behavior is not standardized and prone to errors that have security implications. " +
				"Use the WHATWG URL API instead. CVEs are not issued for `url.parse()` vulnerabilities.",
			"DeprecationWarning",
			"DEP0169",
		);
	}
	if (url instanceof Url) return url;
	const urlObject = new Url();
	urlObject.parse(url, parseQueryString, slashesDenoteHost);
	return urlObject;
}

/** `url.format(urlObject | URL | string, options)`. */
function urlFormat(urlObject: unknown, options?: Dynamic): string {
	if (typeof urlObject === "string") return urlParse(urlObject).format();
	if (typeof urlObject !== "object" || urlObject === null) {
		throw invalidArgType("urlObject", ["Object", "string"], urlObject);
	}
	if (urlObject instanceof URL) {
		let fragment = true;
		let unicode = false;
		let search = true;
		let auth = true;
		if (options) {
			validateObject(options, "options");
			if (options.fragment != null) fragment = Boolean(options.fragment);
			if (options.unicode != null) unicode = Boolean(options.unicode);
			if (options.search != null) search = Boolean(options.search);
			if (options.auth != null) auth = Boolean(options.auth);
		}
		const record: URLRecord = { ...urlRecordOf(urlObject) };
		if (!fragment) record.fragment = null;
		if (!search) record.query = null;
		if (!auth) {
			record.username = "";
			record.password = "";
		}
		if (unicode && typeof record.host === "string") record.host = toUnicode(record.host);
		return parser.serializeURL(record);
	}
	return Url.prototype.format.call(urlObject);
}

function urlResolve(source: string, relative: string): string {
	return urlParse(source, false, true).resolve(relative);
}

function urlResolveObject(source: string, relative: string | Url): Url | string {
	if (!source) return relative;
	return urlParse(source, false, true).resolveObject(relative);
}

export {
	urlParse as parse,
	urlFormat as format,
	urlResolve as resolve,
	urlResolveObject as resolveObject,
};

export default {
	Url,
	parse: urlParse,
	resolve: urlResolve,
	resolveObject: urlResolveObject,
	format: urlFormat,
	URL,
	URLSearchParams,
	domainToASCII,
	domainToUnicode,
	pathToFileURL,
	fileURLToPath,
	fileURLToPathBuffer,
	urlToHttpOptions,
};
