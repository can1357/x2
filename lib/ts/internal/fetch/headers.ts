// internal:fetch/headers — the Fetch `Headers` class with Bun's extensions (`count`, `getAll`,
// `toJSON`) and Bun's ordering: iteration is sorted by name with `set-cookie` values last, and
// `toJSON` lists the well-known header names first, then `set-cookie`, then the others, each in
// insertion order. Values are combined with ", " (`cookie` with "; "), except `set-cookie`,
// which keeps one entry per value.

import { type Dynamic, notEnoughArguments, setLength, webidl } from "internal:webstreams/util";
import { ArrayPrototypeMap, ObjectCreate, ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, SafeSetOf, StringPrototypeToLowerCase } from "internal:primordials";

/** The header names WebKit (and Bun) store as "common" headers, lower-cased. */
const COMMON_NAMES = SafeSetOf(
	ArrayPrototypeMap([
		"Accept", "Accept-Charset", "Accept-Language", "Accept-Encoding", "Accept-Ranges", "Access-Control-Allow-Credentials",
		"Access-Control-Allow-Headers", "Access-Control-Allow-Methods", "Access-Control-Allow-Origin", "Access-Control-Expose-Headers",
		"Access-Control-Max-Age", "Access-Control-Request-Headers", "Access-Control-Request-Method", "Age", "Authorization",
		"Cache-Control", "Connection", "Content-Disposition", "Content-Encoding", "Content-Language", "Content-Length",
		"Content-Location", "Content-Security-Policy", "Content-Security-Policy-Report-Only", "Content-Type", "Content-Range",
		"Cookie", "Cookie2", "Cross-Origin-Embedder-Policy", "Cross-Origin-Embedder-Policy-Report-Only", "Cross-Origin-Opener-Policy",
		"Cross-Origin-Opener-Policy-Report-Only", "Cross-Origin-Resource-Policy", "Date", "DNT", "Default-Style", "ETag", "Expect",
		"Expires", "Host", "If-Match", "If-Modified-Since", "If-None-Match", "If-Range", "If-Unmodified-Since", "Keep-Alive",
		"Last-Event-ID", "Last-Modified", "Link", "Location", "Origin", "Ping-From", "Ping-To", "Purpose", "Pragma",
		"Proxy-Authorization", "Proxy-Connection", "Range", "Referer", "Referrer-Policy", "Refresh", "Report-To", "Sec-Fetch-Dest",
		"Sec-Fetch-Mode", "Sec-WebSocket-Accept", "Sec-WebSocket-Extensions", "Sec-WebSocket-Key", "Sec-WebSocket-Protocol",
		"Sec-WebSocket-Version", "Server-Timing", "Service-Worker", "Service-Worker-Allowed", "Service-Worker-Navigation-Preload",
		"Set-Cookie2", "SourceMap", "TE", "Timing-Allow-Origin", "Trailer", "Transfer-Encoding", "Upgrade", "Upgrade-Insecure-Requests",
		"User-Agent", "Vary", "Via", "X-Content-Type-Options", "X-DNS-Prefetch-Control", "X-Frame-Options", "X-SourceMap",
		"X-XSS-Protection", "X-Temp-Tablet", "Icy-MetaInt", "Icy-Metadata",
	], (name: string) => StringPrototypeToLowerCase(name)),
);

const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

/** Whether `value` (already trimmed) is a valid header value: no NUL, CR, LF or code unit above 0xFF. */
function isValidValue(value: string): boolean {
	for (let i = 0; i < value.length; i++) {
		const unit = value.charCodeAt(i);
		if (unit === 0 || unit === 0x0a || unit === 0x0d || unit > 0xff) return false;
	}
	return true;
}

/** Strips leading and trailing HTTP whitespace (tab, space, CR, LF). */
function normalizeValue(value: string): string {
	let start = 0;
	let end = value.length;
	while (start < end && isHttpWhitespace(value.charCodeAt(start))) start++;
	while (end > start && isHttpWhitespace(value.charCodeAt(end - 1))) end--;
	return start === 0 && end === value.length ? value : value.slice(start, end);
}

function isHttpWhitespace(unit: number): boolean {
	return unit === 0x20 || unit === 0x09 || unit === 0x0a || unit === 0x0d;
}

function checkName(name: string): string {
	if (!TOKEN.test(name)) throw new TypeError(`Invalid header name: '${name}'`);
	return name.toLowerCase();
}

function checkValue(name: string, value: string): string {
	const normalized = normalizeValue(value);
	if (!isValidValue(normalized)) throw new TypeError(`Header '${name}' has invalid value`);
	return normalized;
}

/** A header list: one combined entry per name (insertion order), `set-cookie` values apart. */
export class HeaderList {
	names: string[] = [];
	values = new Map<string, string>();
	setCookies: string[] = [];
	/** The sorted names, cached until the next change. */
	sortedCache: string[] | null = null;

	changed(): void {
		this.sortedCache = null;
	}

	append(name: string, value: string): void {
		if (name === "set-cookie") {
			this.setCookies.push(value);
		} else {
			const existing = this.values.get(name);
			if (existing === undefined) {
				this.names.push(name);
				this.values.set(name, value);
			} else {
				this.values.set(name, existing + (name === "cookie" ? "; " : ", ") + value);
			}
		}
		this.changed();
	}

	set(name: string, value: string): void {
		if (name === "set-cookie") {
			this.setCookies = [value];
		} else if (this.values.has(name)) {
			this.values.set(name, value);
		} else {
			this.names.push(name);
			this.values.set(name, value);
		}
		this.changed();
	}

	delete(name: string): void {
		if (name === "set-cookie") {
			if (this.setCookies.length === 0) return;
			this.setCookies = [];
		} else {
			if (!this.values.delete(name)) return;
			this.names.splice(this.names.indexOf(name), 1);
		}
		this.changed();
	}

	get(name: string): string | null {
		if (name === "set-cookie") return this.setCookies.length === 0 ? null : this.setCookies.join(", ");
		const value = this.values.get(name);
		return value === undefined ? null : value;
	}

	has(name: string): boolean {
		return name === "set-cookie" ? this.setCookies.length > 0 : this.values.has(name);
	}

	get count(): number {
		return this.names.length + this.setCookies.length;
	}

	sorted(): string[] {
		if (this.sortedCache === null) this.sortedCache = [...this.names].sort();
		return this.sortedCache;
	}

	/** The `index`th pair of the sorted iteration order, or `undefined` past the end. */
	pairAt(index: number): [string, string] | undefined {
		const sorted = this.sorted();
		if (index < sorted.length) {
			const name = sorted[index];
			return [name, this.values.get(name) as string];
		}
		const cookie = index - sorted.length;
		return cookie < this.setCookies.length ? ["set-cookie", this.setCookies[cookie]] : undefined;
	}

	copy(): HeaderList {
		const list = new HeaderList();
		list.names = [...this.names];
		list.values = new Map(this.values);
		list.setCookies = [...this.setCookies];
		return list;
	}
}

let listOf: (value: unknown) => HeaderList | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The header list of a `Headers` object, or `undefined`. */
export function headerList(value: unknown): HeaderList | undefined {
	return listOf(value);
}

const CREATE = Symbol("create");

/** A `Headers` object over `list` (shared, not copied). */
export function headersFromList(list: HeaderList): Headers {
	return new Headers(CREATE, list);
}

/** Fills `list` from a `HeadersInit` (a Headers, a sequence of pairs or a record). */
export function fillHeaders(list: HeaderList, init: Dynamic): void {
	if (init === undefined || init === null) return;
	if (typeof init !== "object" && typeof init !== "function") throw new TypeError("Type error");
	const other = listOf(init);
	if (other !== undefined) {
		for (const name of other.names) list.append(name, other.values.get(name) as string);
		for (const cookie of other.setCookies) list.append("set-cookie", cookie);
		return;
	}
	const iteratorMethod = init[Symbol.iterator];
	if (iteratorMethod !== undefined && iteratorMethod !== null) {
		if (typeof iteratorMethod !== "function") throw new TypeError("Type error");
		for (const pair of iteratorMethod.call(init)) {
			if (pair === null || (typeof pair !== "object" && typeof pair !== "function")) throw new TypeError("Type error");
			const items = Array.from(pair as Iterable<unknown>);
			if (items.length !== 2) throw new TypeError("Header sub-sequence must contain exactly two items");
			appendChecked(list, String(items[0]), String(items[1]));
		}
		return;
	}
	for (const key of Reflect.ownKeys(init)) {
		const descriptor = Reflect.getOwnPropertyDescriptor(init, key);
		if (descriptor === undefined || !descriptor.enumerable) continue;
		if (typeof key === "symbol") throw new TypeError("Cannot convert a symbol to a string");
		appendChecked(list, key, String(init[key]));
	}
}

function appendChecked(list: HeaderList, name: string, value: string): void {
	const key = checkName(name);
	list.append(key, checkValue(name, value));
}

function receiverError(method: string): TypeError {
	return new TypeError(`Headers.prototype.${method} can only be called on a Headers`);
}

export class Headers {
	#h: HeaderList;

	static {
		listOf = (value) => (isObject(value) && #h in value ? value.#h : undefined);
	}

	constructor(init: Dynamic = undefined) {
		if (init === CREATE) {
			this.#h = arguments[1] as HeaderList;
			return;
		}
		const list = new HeaderList();
		this.#h = list;
		fillHeaders(list, init);
	}

	append(name: unknown, value: unknown): void {
		const list = listOf(this);
		if (list === undefined) throw receiverError("append");
		if (arguments.length < 2) throw notEnoughArguments();
		appendChecked(list, String(name), String(value));
	}

	delete(name: unknown): void {
		const list = listOf(this);
		if (list === undefined) throw receiverError("delete");
		if (arguments.length < 1) throw notEnoughArguments();
		const key = checkName(String(name));
		list.delete(key);
	}

	get(name: unknown): string | null {
		const list = listOf(this);
		if (list === undefined) throw receiverError("get");
		if (arguments.length < 1) throw notEnoughArguments();
		return list.get(checkName(String(name)));
	}

	getAll(name: unknown): string[] {
		const list = listOf(this);
		if (list === undefined) throw receiverError("getAll");
		if (arguments.length < 1) throw notEnoughArguments();
		const key = checkName(String(name));
		if (key !== "set-cookie") throw new TypeError('Only "set-cookie" is supported.');
		return [...list.setCookies];
	}

	has(name: unknown): boolean {
		const list = listOf(this);
		if (list === undefined) throw receiverError("has");
		if (arguments.length < 1) throw notEnoughArguments();
		return list.has(checkName(String(name)));
	}

	set(name: unknown, value: unknown): void {
		const list = listOf(this);
		if (list === undefined) throw receiverError("set");
		if (arguments.length < 2) throw notEnoughArguments();
		const text = String(name);
		const key = checkName(text);
		const normalized = checkValue(text, String(value));
		list.set(key, normalized);
	}

	entries(): IterableIterator<[string, string]> {
		const list = listOf(this);
		if (list === undefined) throw receiverError("entries");
		return createHeadersIterator(list, "entries");
	}

	keys(): IterableIterator<string> {
		const list = listOf(this);
		if (list === undefined) throw receiverError("keys");
		return createHeadersIterator(list, "keys");
	}

	values(): IterableIterator<string> {
		const list = listOf(this);
		if (list === undefined) throw receiverError("values");
		return createHeadersIterator(list, "values");
	}

	forEach(callback: Dynamic, thisArg: unknown = undefined): void {
		const list = listOf(this);
		if (list === undefined) throw receiverError("forEach");
		if (typeof callback !== "function") throw new TypeError("Headers.prototype.forEach requires a function");
		for (let index = 0; ; index++) {
			const pair = list.pairAt(index);
			if (pair === undefined) return;
			callback.call(thisArg, pair[1], pair[0], this);
		}
	}

	toJSON(): Record<string, unknown> {
		const list = listOf(this);
		if (list === undefined) throw receiverError("toJSON");
		const out: Record<string, unknown> = {};
		for (const name of list.names) if (COMMON_NAMES.has(name)) out[name] = list.values.get(name);
		if (list.setCookies.length > 0) out["set-cookie"] = [...list.setCookies];
		for (const name of list.names) if (!COMMON_NAMES.has(name)) out[name] = list.values.get(name);
		return out;
	}

	get count(): number {
		const list = listOf(this);
		if (list === undefined) throw receiverError("count");
		return list.count;
	}

	/** Replaced below by `entries` itself; declared here so the class has it before the alias is installed. */
	[Symbol.iterator](): IterableIterator<unknown> {
		return this.entries();
	}

	getSetCookie(): string[] {
		const list = listOf(this);
		if (list === undefined) throw receiverError("getSetCookie");
		return [...list.setCookies];
	}
}

// ---------------------------------------------------------------------------------------
// Iterators.
// ---------------------------------------------------------------------------------------

type IteratorState = { list: HeaderList; kind: "entries" | "keys" | "values"; index: number };

const kIteratorState = Symbol("HeadersIterator.state");

const iteratorPrototype = ObjectCreate(Iterator.prototype, {
	next: {
		value: function next(this: Dynamic): IteratorResult<unknown> {
			const state: IteratorState | undefined = isObject(this) ? this[kIteratorState] : undefined;
			if (state === undefined) throw new TypeError("next() called on an incompatible receiver");
			const pair = state.list.pairAt(state.index);
			if (pair === undefined) return { value: undefined, done: true };
			state.index++;
			const value = state.kind === "entries" ? pair : state.kind === "keys" ? pair[0] : pair[1];
			return { value, done: false };
		},
		writable: true,
		enumerable: true,
		configurable: true,
	},
	[Symbol.toStringTag]: { value: "Headers Iterator", writable: false, enumerable: false, configurable: true },
});

function createHeadersIterator(list: HeaderList, kind: IteratorState["kind"]): Dynamic {
	const iterator = Object.create(iteratorPrototype);
	Object.defineProperty(iterator, kIteratorState, { value: { list, kind, index: 0 }, writable: false, enumerable: false, configurable: false });
	return iterator;
}

webidl(Headers, "Headers", ["append", "delete", "get", "getAll", "has", "set", "entries", "keys", "values", "forEach", "toJSON", "getSetCookie"]);
{
	const descriptor = ObjectGetOwnPropertyDescriptor(Headers.prototype, "count") as PropertyDescriptor;
	descriptor.enumerable = true;
	descriptor.configurable = false;
	ObjectDefineProperty(Headers.prototype, "count", descriptor);
	setLength(Headers.prototype.forEach, 1);
	ObjectDefineProperty(Headers.prototype, Symbol.iterator, {
		value: Headers.prototype.entries,
		writable: true,
		enumerable: false,
		configurable: true,
	});
}
