// node:url — the WHATWG URL Standard (`URL`, `URLSearchParams`) and Node's
// legacy `url.parse`/`format`/`resolve` API.
//
// The URL parser, serializer, setters, host algorithms and the form-urlencoded
// codec are natives (internal:node/url, adapted from whatwg-url v14.2.0, MIT,
// Copyright (c) Sebastian Mayr); the API classes, file-URL helpers and the legacy
// API are ported from Node.js lib/internal/url.js and lib/url.js, the legacy
// `Url.prototype.parse`, `format`, `parseHost` and `resolveObject` as natives too. Hosts go through
// UTS #46 as the URL Standard runs it (ICU).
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
import { codedError, invalidArgType, invalidArgValue, missingArgs } from "internal:errors";
import { ObjectCreate, ObjectDefineProperty, SymbolFor } from "internal:primordials";
import * as natives from "internal:node/url";
import { isInsideNodeModules } from "internal:node/warning";
import * as modules from "internal:modules";
import { inspect } from "internal:util/inspect";
import { validateFunction, validateObject, kValidateObjectAllowObjects } from "internal:validators";
import type { Buffer as NodeBuffer } from "node:buffer";
import { posix, win32 } from "node:path";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const isWindows = sys.platform === "win32";

let bufferCtor: typeof NodeBuffer | undefined;
const getBuffer = (): typeof NodeBuffer => bufferCtor ??= modules.builtin("node:buffer").Buffer;

/**
 * A URL's context (internal:node/url): its href, the offsets of its components in it,
 * its flags, and the `URLSearchParams` object once `searchParams` made it.
 */
type Context = Dynamic[];

const HREF = 0;
const SCHEME_END = 1;
const USERNAME_START = 2;
const USERNAME_END = 3;
const PASSWORD_START = 4;
const PASSWORD_END = 5;
const HOST_START = 6;
const HOST_END = 7;
const PORT_END = 8;
const PATH_START = 9;
const QUERY_START = 10;
const FRAGMENT_START = 11;
const FLAGS = 12;
const SEARCH_PARAMS = 13;

const HAS_HOST = 1;
const HAS_FRAGMENT = 8;
const HAS_PORT = 16;

// The setters of `natives.set`.
const SET_HREF = 0;
const SET_PROTOCOL = 1;
const SET_USERNAME = 2;
const SET_PASSWORD = 3;
const SET_HOST = 4;
const SET_HOSTNAME = 5;
const SET_PORT = 6;
const SET_PATHNAME = 7;
const SET_SEARCH = 8;
const SET_HASH = 9;
const SET_QUERY = 10;

/** ERR_INVALID_URL: `TypeError [ERR_INVALID_URL]: Invalid URL` carrying `input` (and `base`). */
function invalidURL(input: unknown, base?: unknown): Error {
	const error: Dynamic = codedError("ERR_INVALID_URL", "Invalid URL", TypeError);
	error.input = input;
	if (base !== undefined && base !== null) error.base = base;
	return error;
}

/** Node's `toUSVString`: `${value}` with each lone surrogate replaced by U+FFFD. The
 * conversion runs here, so the native only gets strings (a typed entry traces call). */
function toUSV(value: unknown): string {
	return natives.toUSV(typeof value === "string" ? value : `${value}`);
}

function invalidTuple(): Error {
	return codedError("ERR_INVALID_TUPLE", "Each query pair must be an iterable [name, value] tuple", TypeError);
}

function invalidSearchParamsThis(): Error {
	return codedError("ERR_INVALID_THIS", 'Value of "this" must be of type URLSearchParams', TypeError);
}

const SymbolIterator: symbol = Symbol.iterator;
const kInspect: symbol = SymbolFor("nodejs.util.inspect.custom");

/** The `URLSearchParams` constructor's first argument for the params of a URL context, which
 * comes second: a module-private object, so no other caller can pass it. */
const kContextParams: object = ObjectCreate(null);

// A params list is `[context, name, value, name, value, …]`: slot 0 is the context of
// the URL the params update, or `undefined`.
let paramsList: (params: URLSearchParams) => Dynamic[];
let paramsForContext: (context: Context) => URLSearchParams;
let reloadParams: (params: URLSearchParams, context: Context) => void;
let contextOf: (url: URL) => Context;

type IteratorKind = "key" | "value" | "key+value";

class URLSearchParamsIterator {
	#target: URLSearchParams;
	#kind: IteratorKind;
	#index = 1;

	constructor(target: URLSearchParams, kind: IteratorKind) {
		this.#target = target;
		this.#kind = kind;
	}

	next(): IteratorResult<unknown> {
		if (typeof this !== "object" || this === null || !(#target in this)) {
			throw codedError("ERR_INVALID_THIS", 'Value of "this" must be of type URLSearchParamsIterator', TypeError);
		}
		const index = this.#index;
		const values = paramsList(this.#target);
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
		const values = paramsList(this.#target);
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
	#list: Dynamic[];

	static {
		paramsList = (params) => params.#list;
		paramsForContext = (context) => new URLSearchParams(kContextParams, context);
		reloadParams = (params, context) => {
			params.#list = natives.paramsOf(context);
		};
	}

	constructor(init: unknown = undefined, context?: Context) {
		if (init === kContextParams) {
			// `url.searchParams`: the pairs of the URL's query, updating the URL.
			this.#list = natives.paramsOf(context);
		} else if (init === null || init === undefined) {
			this.#list = [undefined];
		} else if (typeof init === "object" || typeof init === "function") {
			const source: Dynamic = init;
			const method = source[SymbolIterator];
			const list: Dynamic[] = [undefined];
			if (source instanceof URLSearchParams) {
				const from = source.#list;
				for (let i = 1; i < from.length; i++) list.push(from[i]);
			} else if (method !== null && method !== undefined) {
				if (typeof method !== "function") {
					throw codedError("ERR_ARG_NOT_ITERABLE", "Query pairs must be iterable", TypeError);
				}
				for (const pair of source) {
					if (pair === null || pair === undefined) throw invalidTuple();
					if (Array.isArray(pair)) {
						if (pair.length !== 2) throw invalidTuple();
						list.push(toUSV(pair[0]), toUSV(pair[1]));
					} else {
						if ((typeof pair !== "object" && typeof pair !== "function") || typeof pair[SymbolIterator] !== "function") {
							throw invalidTuple();
						}
						let length = 0;
						for (const element of pair) {
							length++;
							list.push(toUSV(element));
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
						list[keyIdx] = typedValue;
					} else {
						visited.set(typedKey, list.push(typedKey, typedValue) - 1);
					}
				}
			}
			this.#list = list;
		} else {
			this.#list = natives.paramsParse(toUSV(init));
		}
	}

	#touch(): void {
		const context = this.#list[0];
		if (context !== undefined) natives.set(context, SET_QUERY, natives.paramsSerialize(this.#list));
	}

	get size(): number {
		if (!(#list in this)) throw invalidSearchParamsThis();
		return (this.#list.length - 1) / 2;
	}

	append(name: string, value: string): void {
		if (!(#list in this)) throw invalidSearchParamsThis();
		if (arguments.length < 2) throw missingArgs("name", "value");
		this.#list.push(toUSV(name), toUSV(value));
		this.#touch();
	}

	delete(name: string, value: unknown = undefined): void {
		if (!(#list in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#list;
		const key = toUSV(name);
		const match = value === undefined ? undefined : toUSV(value);
		const kept: Dynamic[] = [list[0]];
		for (let i = 1; i < list.length; i += 2) {
			if (list[i] === key && (match === undefined || list[i + 1] === match)) continue;
			kept.push(list[i], list[i + 1]);
		}
		this.#list = kept;
		this.#touch();
	}

	get(name: string): string | null {
		if (!(#list in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#list;
		const key = toUSV(name);
		for (let i = 1; i < list.length; i += 2) {
			if (list[i] === key) return list[i + 1];
		}
		return null;
	}

	getAll(name: string): string[] {
		if (!(#list in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#list;
		const key = toUSV(name);
		const values: string[] = [];
		for (let i = 1; i < list.length; i += 2) {
			if (list[i] === key) values.push(list[i + 1]);
		}
		return values;
	}

	has(name: string, value: unknown = undefined): boolean {
		if (!(#list in this)) throw invalidSearchParamsThis();
		if (arguments.length < 1) throw missingArgs("name");
		const list = this.#list;
		const key = toUSV(name);
		const match = value === undefined ? undefined : toUSV(value);
		for (let i = 1; i < list.length; i += 2) {
			if (list[i] === key && (match === undefined || list[i + 1] === match)) return true;
		}
		return false;
	}

	set(name: string, value: string): void {
		if (!(#list in this)) throw invalidSearchParamsThis();
		if (arguments.length < 2) throw missingArgs("name", "value");
		const list = this.#list;
		const key = toUSV(name);
		const text = toUSV(value);
		const kept: Dynamic[] = [list[0]];
		let found = false;
		for (let i = 1; i < list.length; i += 2) {
			if (list[i] !== key) {
				kept.push(list[i], list[i + 1]);
			} else if (!found) {
				kept.push(key, text);
				found = true;
			}
		}
		if (!found) kept.push(key, text);
		this.#list = kept;
		this.#touch();
	}

	/** A stable sort of the pairs by name, comparing UTF-16 code units. */
	sort(): void {
		if (!(#list in this)) throw invalidSearchParamsThis();
		natives.paramsSort(this.#list);
		this.#touch();
	}

	entries(): URLSearchParamsIterator {
		if (!(#list in this)) throw invalidSearchParamsThis();
		return new URLSearchParamsIterator(this, "key+value");
	}

	forEach(callback: (value: string, name: string, params: URLSearchParams) => void, thisArg: unknown = undefined): void {
		if (!(#list in this)) throw invalidSearchParamsThis();
		validateFunction(callback, "callback");
		let list = this.#list;
		let i = 1;
		while (i < list.length) {
			callback.call(thisArg, list[i + 1], list[i], this);
			list = this.#list;
			i += 2;
		}
	}

	keys(): URLSearchParamsIterator {
		if (!(#list in this)) throw invalidSearchParamsThis();
		return new URLSearchParamsIterator(this, "key");
	}

	values(): URLSearchParamsIterator {
		if (!(#list in this)) throw invalidSearchParamsThis();
		return new URLSearchParamsIterator(this, "value");
	}

	[SymbolIterator](): URLSearchParamsIterator {
		return this.entries();
	}

	toString(): string {
		if (!(#list in this)) throw invalidSearchParamsThis();
		return natives.paramsSerialize(this.#list);
	}

	get [Symbol.toStringTag](): string {
		return "URLSearchParams";
	}

	[kInspect](recurseTimes: number | null, ctx: Dynamic): string {
		if (typeof recurseTimes === "number" && recurseTimes < 0) return ctx.stylize("[Object]", "special");
		const separator = ", ";
		const innerOpts = { ...ctx };
		if (recurseTimes !== null) innerOpts.depth = recurseTimes - 1;
		const list = this.#list;
		const output: string[] = [];
		for (let i = 1; i < list.length; i += 2) {
			output.push(`${inspect(list[i], innerOpts)} => ${inspect(list[i + 1], innerOpts)}`);
		}
		let length = -separator.length;
		for (const item of output) length += item.replace(/\u001b\[\d\d?m/g, "").length + separator.length;
		if (length > ctx.breakLength) return `URLSearchParams {\n  ${output.join(",\n  ")} }`;
		if (output.length) return `URLSearchParams { ${output.join(separator)} }`;
		return "URLSearchParams {}";
	}
}

/** Marks a `new URL(context, undefined, kParsedContext)` call made with an already parsed context. */
const kParsedContext = Symbol("kParsedContext");

export class URL {
	#context: Context;

	static {
		// The Web IDL constructor has one required argument (a third, internal one passes
		// a parsed context).
		ObjectDefineProperty(this, "length", { value: 1, configurable: true });
		contextOf = (url) => url.#context;
	}

	constructor(input: unknown, base?: unknown, parsed?: unknown) {
		if (arguments.length === 0) throw missingArgs("url");
		if (parsed === kParsedContext) {
			this.#context = input as Context;
			return;
		}
		const text = typeof input === "string" ? input : `${input}`;
		const baseText = base === undefined ? undefined : `${base}`;
		const context = natives.parse(text, baseText);
		if (context === null) throw invalidURL(text, baseText);
		this.#context = context;
	}

	static parse(input: unknown, base: unknown = undefined): URL | null {
		if (arguments.length === 0) throw missingArgs("url");
		const text = typeof input === "string" ? input : `${input}`;
		const baseText = base === undefined ? undefined : `${base}`;
		const context = natives.parse(text, baseText);
		return context === null ? null : new URL(context, undefined, kParsedContext);
	}

	static canParse(input: unknown, base: unknown = undefined): boolean {
		if (arguments.length === 0) throw missingArgs("url");
		const text = typeof input === "string" ? input : `${input}`;
		const baseText = base === undefined ? undefined : `${base}`;
		return natives.canParse(text, baseText);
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
		const context = this.#context;
		const params = context[SEARCH_PARAMS];
		if (params !== undefined) reloadParams(params, context);
	}

	toString(): string {
		return this.#context[HREF];
	}

	get href(): string {
		return this.#context[HREF];
	}

	set href(value: string) {
		const context = this.#context;
		const text = `${value}`;
		if (!natives.set(context, SET_HREF, text)) throw invalidURL(text);
		this.#reloadSearchParams();
	}

	get origin(): string {
		return natives.origin(this.#context);
	}

	get protocol(): string {
		const context = this.#context;
		return context[HREF].slice(0, context[SCHEME_END] + 1);
	}

	set protocol(value: string) {
		natives.set(this.#context, SET_PROTOCOL, `${value}`);
	}

	get username(): string {
		const context = this.#context;
		return context[HREF].slice(context[USERNAME_START], context[USERNAME_END]);
	}

	set username(value: string) {
		natives.set(this.#context, SET_USERNAME, `${value}`);
	}

	get password(): string {
		const context = this.#context;
		return context[HREF].slice(context[PASSWORD_START], context[PASSWORD_END]);
	}

	set password(value: string) {
		natives.set(this.#context, SET_PASSWORD, `${value}`);
	}

	get host(): string {
		const context = this.#context;
		return context[FLAGS] & HAS_HOST ? context[HREF].slice(context[HOST_START], context[PORT_END]) : "";
	}

	set host(value: string) {
		natives.set(this.#context, SET_HOST, `${value}`);
	}

	get hostname(): string {
		const context = this.#context;
		return context[HREF].slice(context[HOST_START], context[HOST_END]);
	}

	set hostname(value: string) {
		natives.set(this.#context, SET_HOSTNAME, `${value}`);
	}

	get port(): string {
		const context = this.#context;
		return context[FLAGS] & HAS_PORT ? context[HREF].slice(context[HOST_END] + 1, context[PORT_END]) : "";
	}

	set port(value: string) {
		natives.set(this.#context, SET_PORT, `${value}`);
	}

	get pathname(): string {
		const context = this.#context;
		return context[HREF].slice(context[PATH_START], context[QUERY_START]);
	}

	set pathname(value: string) {
		natives.set(this.#context, SET_PATHNAME, `${value}`);
	}

	get search(): string {
		const context = this.#context;
		const start = context[QUERY_START];
		const end = context[FRAGMENT_START];
		return end - start > 1 ? context[HREF].slice(start, end) : "";
	}

	set search(value: string) {
		natives.set(this.#context, SET_SEARCH, `${value}`);
		this.#reloadSearchParams();
	}

	get searchParams(): URLSearchParams {
		const context = this.#context;
		let params = context[SEARCH_PARAMS];
		if (params === undefined) {
			params = paramsForContext(context);
			context[SEARCH_PARAMS] = params;
		}
		return params;
	}

	get hash(): string {
		const context = this.#context;
		const href: string = context[HREF];
		const start = context[FRAGMENT_START];
		return href.length - start > 1 ? href.slice(start) : "";
	}

	set hash(value: string) {
		natives.set(this.#context, SET_HASH, `${value}`);
	}

	toJSON(): string {
		return this.#context[HREF];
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
	return natives.domainToASCII(`${domain}`);
}

/** `url.domainToUnicode(domain)`: the Unicode serialization of a host, or `''` when it is invalid. */
export function domainToUnicode(domain: unknown): string {
	if (arguments.length < 1) throw missingArgs("domain");
	return natives.domainToUnicode(`${domain}`);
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
export function fileURLToPathBuffer(path: unknown, options: Dynamic = undefined): NodeBuffer {
	const windows: boolean = options?.windows ?? isWindows;
	const url = fileURL(path);
	const hostname: string = url.hostname;
	let pathname: string = url.pathname;
	const BufferCtor = getBuffer();
	if (!windows) {
		if (hostname !== "") throw invalidFileURLHost();
		return BufferCtor.from(natives.percentDecodeLatin1(pathname), "latin1");
	}
	pathname = pathname.replace(/\//g, "\\");
	const decoded = BufferCtor.from(natives.percentDecodeLatin1(pathname), "latin1");
	if (hostname !== "") {
		return BufferCtor.concat([BufferCtor.from("\\\\", "latin1"), BufferCtor.from(domainToUnicode(hostname), "utf8"), decoded]);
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

/** `url.pathToFileURL(path, {windows})`. */
export function pathToFileURL(filepath: unknown, options: Dynamic = undefined): URL {
	if (typeof filepath !== "string") throw invalidArgType("path", "string", filepath);
	const windows: boolean = options?.windows ?? isWindows;
	const isUNC = windows && filepath.startsWith("\\\\");
	let resolved = isUNC ? filepath : windows ? win32.resolve(filepath) : posix.resolve(filepath);
	let context: Context | null;
	if (isUNC || (windows && resolved.startsWith("\\\\"))) {
		const prefixLength = resolved.startsWith("\\\\?\\UNC\\") ? 8 : 2;
		const hostnameEndIndex = resolved.indexOf("\\", prefixLength);
		if (hostnameEndIndex === -1) throw invalidArgValue("path", resolved, "Missing UNC resource path");
		if (hostnameEndIndex === 2) throw invalidArgValue("path", resolved, "Empty UNC servername");
		const hostname = resolved.slice(prefixLength, hostnameEndIndex);
		const tail = resolved.slice(hostnameEndIndex);
		// Raw UNC tails have not gone through path.resolve; the URL path state
		// handles dot segments without collapsing empty segments.
		context = natives.parse(`file://${toUSV(hostname)}${encodePathChars(tail, true)}`, undefined);
		if (context === null) throw invalidURL(tail, hostname);
	} else {
		const last = filepath.charCodeAt(filepath.length - 1);
		if ((last === 0x2f || (windows && last === 0x5c)) && resolved[resolved.length - 1] !== (isWindows ? "\\" : "/")) resolved += "/";
		const pathname = encodePathChars(resolved, windows);
		const text = `file://${pathname.startsWith("/") ? "" : "/"}${pathname}`;
		context = natives.parse(text, undefined);
		if (context === null) throw invalidURL(text);
	}
	return new URL(context, undefined, kParsedContext);
}

// ---------------------------------------------------------------------------
// Legacy API (Node.js lib/url.js).
// ---------------------------------------------------------------------------

let urlParseWarned = false;

/**
 * Node's legacy `url.parse` result: a constructor whose prototype methods are
 * enumerable, as Node's assignments make them. `parse`, `format`, `parseHost` and
 * `resolveObject` are natives (internal:node/url `legacy`).
 */
export function Url(this: Dynamic): void {
	this.protocol = null;
	this.slashes = null;
	this.auth = null;
	this.host = null;
	this.port = null;
	this.hostname = null;
	this.hash = null;
	this.search = null;
	this.query = null;
	this.pathname = null;
	this.path = null;
	this.href = null;
}

Url.prototype.parse = natives.legacy.parse;
Url.prototype.format = natives.legacy.format;

Url.prototype.resolve = function resolve(relative: string): string {
	return this.resolveObject(urlParse(relative, false, true)).format();
};

Url.prototype.resolveObject = natives.legacy.resolveObject;
Url.prototype.parseHost = natives.legacy.parseHost;

function urlParse(url: unknown, parseQueryString?: boolean, slashesDenoteHost?: boolean): Dynamic {
	if (!urlParseWarned && !isInsideNodeModules(4)) {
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
		const context = contextOf(urlObject);
		const href: string = context[HREF];
		const flags: number = context[FLAGS];
		let output = href.slice(0, context[SCHEME_END] + 1);
		if (flags & HAS_HOST) {
			output += "//";
			if (auth) output += href.slice(context[USERNAME_START], context[HOST_START]);
			const hostname = href.slice(context[HOST_START], context[HOST_END]);
			output += unicode ? natives.hostToUnicode(hostname) : hostname;
			output += href.slice(context[HOST_END], context[PORT_END]);
		}
		// For a URL without a host this keeps the `/.` before a path starting with `//`.
		output += href.slice(context[PORT_END], context[QUERY_START]);
		if (search) output += href.slice(context[QUERY_START], context[FRAGMENT_START]);
		if (fragment && flags & HAS_FRAGMENT) output += href.slice(context[FRAGMENT_START]);
		return output;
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
