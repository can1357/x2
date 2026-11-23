// internal:mime — `util.MIMEType` and `util.MIMEParams` (WHATWG MIME Sniffing).
//
// Ported from Node.js lib/internal/mime.js.
//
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

import { codedError } from "internal:errors";

const NOT_HTTP_TOKEN_CODE_POINT = /[^!#$%&'*+\-.^_`|~A-Za-z0-9]/;
const NOT_HTTP_QUOTED_STRING_CODE_POINT = /[^\t\u0020-~\u0080-\u00FF]/;
const END_BEGINNING_WHITESPACE = /[^\r\n\t ]|$/;
const START_ENDING_WHITESPACE = /[\r\n\t ]*$/;
const EQUALS_SEMICOLON_OR_END = /[;=]|$/;
const QUOTED_VALUE_PATTERN = /^(?:([\\]$)|[\\][\s\S]|[^"])*(?:(")|$)/u;

function invalidMimeSyntax(production: string, str: string, invalidIndex: number): Error {
	const at = invalidIndex !== -1 ? ` at ${invalidIndex}` : "";
	return codedError("ERR_INVALID_MIME_SYNTAX", `The MIME syntax for a ${production} in "${str}" is invalid${at}`, TypeError);
}

/** ASCII-only lower-casing. */
function toASCIILower(str: string): string {
	if (!/[^\x00-\x7f]/.test(str)) return str.toLowerCase();
	let result = "";
	for (let i = 0; i < str.length; i++) {
		const char = str[i];
		result += char >= "A" && char <= "Z" ? char.toLowerCase() : char;
	}
	return result;
}

function parseTypeAndSubtype(str: string): [string, string, number] {
	let position = str.search(END_BEGINNING_WHITESPACE);
	const typeEnd = str.indexOf("/", position);
	const trimmedType = typeEnd === -1 ? str.slice(position) : str.slice(position, typeEnd);
	const invalidTypeIndex = trimmedType.search(NOT_HTTP_TOKEN_CODE_POINT);
	if (trimmedType === "" || invalidTypeIndex !== -1 || typeEnd === -1) {
		throw invalidMimeSyntax("type", str, invalidTypeIndex);
	}
	position = typeEnd + 1;
	const type = toASCIILower(trimmedType);
	const subtypeEnd = str.indexOf(";", position);
	const rawSubtype = subtypeEnd === -1 ? str.slice(position) : str.slice(position, subtypeEnd);
	position += rawSubtype.length;
	if (subtypeEnd !== -1) position += 1;
	const trimmedSubtype = rawSubtype.slice(0, rawSubtype.search(START_ENDING_WHITESPACE));
	const invalidSubtypeIndex = trimmedSubtype.search(NOT_HTTP_TOKEN_CODE_POINT);
	if (trimmedSubtype === "" || invalidSubtypeIndex !== -1) {
		throw invalidMimeSyntax("subtype", str, invalidSubtypeIndex);
	}
	return [type, toASCIILower(trimmedSubtype), position];
}

function removeBackslashes(str: string): string {
	let ret = "";
	let i: number;
	for (i = 0; i < str.length - 1; i++) {
		const c = str[i];
		if (c === "\\") {
			i++;
			ret += str[i];
		} else {
			ret += c;
		}
	}
	if (i === str.length - 1) ret += str[i];
	return ret;
}

/** A parameter value as a token, or a quoted string with `"` and `\` escaped. */
function encodeValue(value: string): string {
	if (value.length === 0) return '""';
	if (value.search(NOT_HTTP_TOKEN_CODE_POINT) === -1) return value;
	let escaped = "";
	for (const char of value) escaped += char === '"' || char === "\\" ? `\\${char}` : char;
	return `"${escaped}"`;
}

let instantiateMimeParams: (str: string) => MIMEParams;

export class MIMEParams {
	#data = new Map<string, string>();
	// Parsing of the parameter string is deferred to the first access.
	#processed = true;
	#string: string | null = null;

	static {
		instantiateMimeParams = (str) => {
			const instance = new MIMEParams();
			instance.#string = str;
			instance.#processed = false;
			return instance;
		};
	}

	delete(name: string): void {
		this.#parse();
		this.#data.delete(name);
	}

	get(name: string): string | null {
		this.#parse();
		return this.#data.get(name) ?? null;
	}

	has(name: string): boolean {
		this.#parse();
		return this.#data.has(name);
	}

	set(name: unknown, value: unknown): void {
		this.#parse();
		const key = `${name}`;
		const text = `${value}`;
		const invalidNameIndex = key.search(NOT_HTTP_TOKEN_CODE_POINT);
		if (key.length === 0 || invalidNameIndex !== -1) throw invalidMimeSyntax("parameter name", key, invalidNameIndex);
		const invalidValueIndex = text.search(NOT_HTTP_QUOTED_STRING_CODE_POINT);
		if (invalidValueIndex !== -1) throw invalidMimeSyntax("parameter value", text, invalidValueIndex);
		this.#data.set(key, text);
	}

	*entries(): IterableIterator<[string, string]> {
		this.#parse();
		yield* this.#data.entries();
	}

	*keys(): IterableIterator<string> {
		this.#parse();
		yield* this.#data.keys();
	}

	*values(): IterableIterator<string> {
		this.#parse();
		yield* this.#data.values();
	}

	[Symbol.iterator](): IterableIterator<[string, string]> {
		return this.entries();
	}

	toString(): string {
		this.#parse();
		let ret = "";
		for (const [key, value] of this.#data) {
			if (ret.length) ret += ";";
			ret += `${key}=${encodeValue(value)}`;
		}
		return ret;
	}

	toJSON(): string {
		return this.toString();
	}

	#parse(): void {
		if (this.#processed) return;
		const paramsMap = this.#data;
		const str = this.#string as string;
		let position = 0;
		const endOfSource = str.search(START_ENDING_WHITESPACE);
		while (position < endOfSource) {
			position += str.slice(position).search(END_BEGINNING_WHITESPACE);
			const afterParameterName = str.slice(position).search(EQUALS_SEMICOLON_OR_END) + position;
			const parameterString = toASCIILower(str.slice(position, afterParameterName));
			position = afterParameterName;
			if (position < endOfSource) {
				const char = str.charAt(position);
				position += 1;
				// Parameters without values are ignored.
				if (char === ";") continue;
			}
			if (position >= endOfSource) break;
			let parameterValue: string;
			if (str.charAt(position) === '"') {
				position += 1;
				// $1: ended on an unmatched `\`; $2: ended on the closing `"`.
				const insideMatch = QUOTED_VALUE_PATTERN.exec(str.slice(position)) as RegExpExecArray;
				position += insideMatch[0].length;
				const inside = insideMatch[1] || insideMatch[2] ? insideMatch[0].slice(0, -1) : insideMatch[0];
				parameterValue = removeBackslashes(inside);
				if (insideMatch[1]) parameterValue += "\\";
			} else {
				const valueEnd = str.indexOf(";", position);
				const rawValue = valueEnd === -1 ? str.slice(position) : str.slice(position, valueEnd);
				position += rawValue.length;
				const trimmedValue = rawValue.slice(0, rawValue.search(START_ENDING_WHITESPACE));
				if (trimmedValue === "") continue;
				parameterValue = trimmedValue;
			}
			if (
				parameterString !== "" &&
				parameterString.search(NOT_HTTP_TOKEN_CODE_POINT) === -1 &&
				parameterValue.search(NOT_HTTP_QUOTED_STRING_CODE_POINT) === -1 &&
				!paramsMap.has(parameterString)
			) {
				paramsMap.set(parameterString, parameterValue);
			}
			position++;
		}
		this.#processed = true;
	}
}

export class MIMEType {
	#type: string;
	#subtype: string;
	#parameters: MIMEParams;

	constructor(input: unknown) {
		const string = `${input}`;
		const data = parseTypeAndSubtype(string);
		this.#type = data[0];
		this.#subtype = data[1];
		this.#parameters = instantiateMimeParams(string.slice(data[2]));
	}

	get type(): string {
		return this.#type;
	}

	set type(value: string) {
		const text = `${value}`;
		const invalidTypeIndex = text.search(NOT_HTTP_TOKEN_CODE_POINT);
		if (text.length === 0 || invalidTypeIndex !== -1) throw invalidMimeSyntax("type", text, invalidTypeIndex);
		this.#type = toASCIILower(text);
	}

	get subtype(): string {
		return this.#subtype;
	}

	set subtype(value: string) {
		const text = `${value}`;
		const invalidSubtypeIndex = text.search(NOT_HTTP_TOKEN_CODE_POINT);
		if (text.length === 0 || invalidSubtypeIndex !== -1) throw invalidMimeSyntax("subtype", text, invalidSubtypeIndex);
		this.#subtype = toASCIILower(text);
	}

	get essence(): string {
		return `${this.#type}/${this.#subtype}`;
	}

	get params(): MIMEParams {
		return this.#parameters;
	}

	toString(): string {
		let ret = `${this.#type}/${this.#subtype}`;
		const paramStr = this.#parameters.toString();
		if (paramStr.length) ret += `;${paramStr}`;
		return ret;
	}

	toJSON(): string {
		return this.toString();
	}
}

export default { MIMEType, MIMEParams };
